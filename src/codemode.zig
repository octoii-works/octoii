//! Bounded QuickJS-ng driver. No host functions or I/O enter the VM.
const std = @import("std");
const js = @import("qjs");
const Allocator = std.mem.Allocator;
const bridge = @embedFile("codemode.js");
pub const max_calls = 32;
pub const slice_jobs: u16 = 128;
pub const max_jobs: u16 = 1024;
pub const contract = "quickjs-ng/0.18.0:4";
pub const max_output = 64 * 1024;

pub const Input = struct {
    code: []const u8,
    now: u64,
    seed: u32,
    names: []const []const u8,
    maxCalls: usize = max_calls,
    bindings: []const @import("registry.zig").Binding = &.{},
    engine_version: []const u8 = contract,
};

pub const Entry = struct {
    id: u32 = 0,
    name: []const u8,
    args: []const u8,
    settlement: []const u8,
};

pub const Call = struct { id: u32, name: []const u8, args: []const u8 };
pub const Step = union(enum) {
    yielded: u16,
    calls: []const Call,
    abandoned: []const Call,
    image: struct { index: usize, text: []const u8 },
    done: []const u8,
    failed: []const u8,
};

const Budget = struct {
    ticks: usize = 0,
    heap: Heap = .{},

    fn interrupt(_: ?*js.JSContext, ptr: ?*anyopaque) callconv(.c) c_int {
        const self: *Budget = @ptrCast(@alignCast(ptr.?));
        self.ticks += 1;
        return @intFromBool(self.ticks >= 500);
    }
};

const Engine = struct {
    runtime: *js.JSRuntime,
    heap: *Heap,
    ctx: *js.JSContext,
    driver: js.JSValue,

    fn init(budget: *Budget) !Engine {
        const heap = &budget.heap;
        heap.reserve = std.c.malloc(Heap.reserve_size) orelse return error.OutOfMemory;
        errdefer heap.release();
        const rt = js.JS_NewRuntime2(&Heap.functions, heap) orelse return error.OutOfMemory;
        errdefer js.JS_FreeRuntime(rt);
        try heap.check();
        js.JS_SetMemoryLimit(rt, 16 * 1024 * 1024);
        js.JS_SetMaxStackSize(rt, 256 * 1024);
        js.JS_SetCanBlock(rt, false);
        js.JS_SetInterruptHandler(rt, Budget.interrupt, budget);
        const ctx = js.JS_NewContext(rt) orelse {
            try heap.check();
            return error.EngineInit;
        };
        errdefer js.JS_FreeContext(ctx);
        try heap.check();
        const driver = js.JS_Eval(ctx, bridge.ptr, bridge.len, "codemode.js", js.JS_EVAL_TYPE_GLOBAL);
        errdefer js.JS_FreeValue(ctx, driver);
        try heap.check();
        if (js.JS_IsException(driver)) return error.EngineInit;
        return .{ .heap = heap, .runtime = rt, .ctx = ctx, .driver = driver };
    }

    fn deinit(self: Engine) void {
        js.JS_FreeValue(self.ctx, self.driver);
        js.JS_FreeContext(self.ctx);
        js.JS_FreeRuntime(self.runtime);
        self.heap.release();
    }

    fn send(self: Engine, json: []const u8) !void {
        var arg = js.JS_NewStringLen(self.ctx, json.ptr, json.len);
        defer js.JS_FreeValue(self.ctx, arg);
        try self.heap.check();
        if (js.JS_IsException(arg)) return error.EngineMemory;
        const result = js.JS_Call(self.ctx, self.driver, self.driver, 1, &arg);
        defer js.JS_FreeValue(self.ctx, result);
        try self.heap.check();
        if (js.JS_IsException(result)) return error.ScriptError;
    }

    fn drain(self: Engine, jobs: *u16, through: u16) !bool {
        var context: ?*js.JSContext = null;
        while (js.JS_IsJobPending(self.runtime)) {
            if (jobs.* >= max_jobs) return error.JobLimit;
            if (jobs.* >= through) return false;
            const executed = js.JS_ExecutePendingJob(self.runtime, &context);
            try self.heap.check();
            if (executed != 1) return error.ScriptError;
            jobs.* += 1;
        }
        return true;
    }

    fn poll(self: Engine, arena: Allocator) !Step {
        const value = js.JS_Call(self.ctx, self.driver, self.driver, 0, null);
        defer js.JS_FreeValue(self.ctx, value);
        try self.heap.check();
        if (!js.JS_IsString(value)) return error.ScriptError;
        var len: usize = 0;
        const ptr = js.JS_ToCStringLen2(self.ctx, &len, value, false) orelse {
            try self.heap.check();
            return error.EngineMemory;
        };
        defer js.JS_FreeCString(self.ctx, ptr);
        try self.heap.check();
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

/// Stable storage for the C interrupt callback. Only a suspended job
/// queue owns a live machine across events. It never borrows replay input.
pub const Machine = struct {
    engine: Engine,
    budget: Budget,
    jobs: u16 = 0,

    pub fn destroy(self: *Machine, gpa: Allocator) void {
        self.engine.deinit();
        gpa.destroy(self);
    }
};

fn start(arena: Allocator, engine: Engine, input: Input, entries: []const Entry, jobs: *u16) !void {
    if (entries.len > max_calls or input.code.len > max_output or input.maxCalls > max_calls) return error.ScriptLimit;
    if (!std.mem.eql(u8, input.engine_version, contract)) return error.ReplayConflict;
    try engine.send(try std.json.Stringify.valueAlloc(arena, input, .{}));
    for (entries) |entry| {
        _ = try engine.drain(jobs, max_jobs);
        const calls = switch (try engine.poll(arena)) {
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
}

/// Validate a previously completed slice without scheduling new host work.
pub fn replay(arena: Allocator, input: Input, entries: []const Entry) !Step {
    var budget: Budget = .{};
    const engine = try Engine.init(&budget);
    defer engine.deinit();
    var jobs: u16 = 0;
    try start(arena, engine, input, entries, &jobs);
    _ = try engine.drain(&jobs, max_jobs);
    return engine.poll(arena);
}

pub fn drive(gpa: Allocator, arena: Allocator, input: Input, entries: []const Entry, cursor: u16, suspended: bool, live: *?*Machine) !Step {
    if (cursor >= max_jobs or cursor % slice_jobs != 0 or (suspended and cursor == 0)) return error.ReplayConflict;
    const machine = live.* orelse blk: {
        const m = try gpa.create(Machine);
        errdefer gpa.destroy(m);
        m.* = .{ .engine = undefined, .budget = .{} };
        m.engine = try Engine.init(&m.budget);
        break :blk m;
    };
    const cached = live.* != null;
    live.* = null;
    defer if (live.* == null) machine.destroy(gpa);
    if (cached) {
        if (!suspended or machine.jobs != cursor) return error.ReplayConflict;
        js.JS_UpdateStackTop(machine.engine.runtime);
    } else {
        try start(arena, machine.engine, input, entries, &machine.jobs);
        if (suspended) {
            if (machine.jobs > cursor or try machine.engine.drain(&machine.jobs, cursor)) return error.ReplayConflict;
        }
    }
    if (machine.jobs > cursor + slice_jobs) return error.ReplayConflict;
    if (!try machine.engine.drain(&machine.jobs, cursor + slice_jobs)) {
        live.* = machine;
        return .{ .yielded = machine.jobs };
    }
    return machine.engine.poll(arena);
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

// The compiler needs temporary storage to finish relocation even after a
// backing allocation fails. Keep a single emergency block per VM. Its use
// poisons the current transition, so no result or action escapes the VM.
const Heap = struct {
    const reserve_size = 64 * 1024;
    const prefix = 16;
    const functions: js.JSMallocFunctions = .{
        .js_malloc = malloc,
        .js_calloc = calloc,
        .js_free = free,
        .js_realloc = realloc,
        .js_malloc_usable_size = usable,
    };

    reserve: ?*anyopaque = null,
    fail_at: usize = std.math.maxInt(usize),
    attempts: usize = 0,
    live: usize = 0,

    fn from(ptr: ?*anyopaque) *Heap {
        return @ptrCast(@alignCast(ptr.?));
    }

    fn check(self: *Heap) !void {
        if (self.reserve == null) return error.OutOfMemory;
    }

    fn release(self: *Heap) void {
        std.c.free(self.reserve);
        self.reserve = null;
        std.debug.assert(self.live == 0);
    }

    fn usable(ptr: ?*const anyopaque) callconv(.c) usize {
        const bytes: [*]const u8 = @ptrCast(ptr orelse return 0);
        return std.mem.readInt(usize, (bytes - prefix)[0..@sizeOf(usize)], .little);
    }

    fn calloc(ptr: ?*anyopaque, count: usize, size: usize) callconv(.c) ?*anyopaque {
        const n = std.math.mul(usize, count, size) catch return null;
        const block = malloc(ptr, n) orelse return null;
        @memset(@as([*]u8, @ptrCast(block))[0..n], 0);
        return block;
    }

    fn malloc(ptr: ?*anyopaque, size: usize) callconv(.c) ?*anyopaque {
        return realloc(ptr, null, size);
    }

    fn free(ptr: ?*anyopaque, block: ?*anyopaque) callconv(.c) void {
        const bytes: [*]u8 = @ptrCast(block orelse return);
        from(ptr).live -= 1;
        std.c.free(bytes - prefix);
    }

    fn realloc(ptr: ?*anyopaque, old: ?*anyopaque, size: usize) callconv(.c) ?*anyopaque {
        if (size == 0) {
            free(ptr, old);
            return null;
        }
        const heap = from(ptr);
        const n = std.math.add(usize, size, prefix) catch return null;
        const base = if (old) |p| @as([*]u8, @ptrCast(p)) - prefix else null;
        const fault = @import("builtin").is_test and heap.attempts == heap.fail_at;
        if (@import("builtin").is_test) heap.attempts += 1;
        const raw = (if (fault) null else std.c.realloc(base, n)) orelse blk: {
            const reserve = heap.reserve orelse return null;
            heap.reserve = null;
            if (n > reserve_size) {
                std.c.free(reserve);
                break :blk std.c.realloc(base, n) orelse return null;
            }
            if (base) |prev| {
                const len = prefix + @min(size, usable(old));
                @memcpy(@as([*]u8, @ptrCast(reserve))[0..len], prev[0..len]);
                std.c.free(prev);
            }
            break :blk reserve;
        };
        if (base == null) heap.live += 1;
        const bytes: [*]u8 = @ptrCast(raw);
        std.mem.writeInt(usize, bytes[0..@sizeOf(usize)], size, .little);
        return bytes + prefix;
    }
};

fn faultRun(budget: *Budget) !void {
    const engine = try Engine.init(budget);
    defer engine.deinit();
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    var jobs: u16 = 0;
    const input: Input = .{ .names = &.{"read"}, .now = 1, .seed = 1, .code =
        \\const r=await tools.read({path:"a"});
        \\const buf=new ArrayBuffer(1024*1024);
        \\return r.structuredContent.text + buf.byteLength;
    };
    const entry: Entry = .{ .name = "read", .args = "{\"path\":\"a\"}", .settlement = "{\"id\":0,\"text\":\"ok\"}" };
    try start(arena.allocator(), engine, input, &.{entry}, &jobs);
    _ = try engine.drain(&jobs, max_jobs);
    const step = try engine.poll(arena.allocator());
    if (step != .done) return error.ScriptError;
    try std.testing.expectEqualStrings("\"ok1048576\"", step.done);
}

test "QuickJS backing allocation failures release the runtime and replay buffers" {
    var baseline: Budget = .{};
    try faultRun(&baseline);
    try std.testing.expectEqual(0, baseline.heap.live);
    try std.testing.expect(baseline.heap.attempts > 1 and baseline.heap.attempts <= 1024);
    for (0..baseline.heap.attempts) |i| {
        var budget: Budget = .{ .heap = .{ .fail_at = i } };
        try std.testing.expectError(error.OutOfMemory, faultRun(&budget));
        try std.testing.expectEqual(0, budget.heap.live);
    }
}
