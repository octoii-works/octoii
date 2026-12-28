//! Bounded QuickJS-ng driver. No host functions or I/O enter the VM.
const std = @import("std");
const js = @import("qjs");
const Allocator = std.mem.Allocator;
const bridge = @embedFile("codemode/runtime.js");

const ids = @import("ids.zig");
const tools = @import("tools.zig");
const msg = @import("message.zig");
const Text = []const u8;
pub const Call = struct { index: u8, name: Text, args: Text };
pub const Slot = struct { call: Call, frame: tools.Frame };
pub const Delivery = struct {
    call: Call,
    ticket: ids.Ticket,
    status: tools.ToolStatus,
    value: ?Text = null,
    image: ?msg.Image = null,
    failure: ?Text = null,
    message: ?Text = null,
};
pub const Script = struct {
    now: u64,
    seed: u32,
    ready: bool = true,
    stopping: bool = false,
    offset: usize = 0,
    slots: []const Slot = &.{},
    deliveries: []const Delivery = &.{},
};
pub const Result = struct {
    calls: []const Call = &.{},
    content: []const struct { text: ?Text = null, image: ?u8 = null } = &.{},
    failure: ?Text = null,
    store: ?Text = null,
};
pub const Input = struct { code: Text, now: u64, seed: u32, directory: Text, store: Text };

pub fn run(a: Allocator, input: Input, deliveries: []const Delivery) !Result {
    if (input.code.len > 65536 or deliveries.len > 128) return error.ScriptLimit;
    var budget: Budget = .{};
    const engine = try Engine.init(&budget);
    defer engine.deinit();
    engine.send(try std.json.Stringify.valueAlloc(a, input, .{})) catch |err| return if (budget.ticks >= budget_limit) error.ScriptLimit else err;
    try engine.drain(&budget);
    for (deliveries) |delivery| {
        engine.send(try std.json.Stringify.valueAlloc(a, delivery, .{})) catch |err| return if (budget.ticks >= budget_limit) error.ScriptLimit else err;
        try engine.drain(&budget);
    }
    const value = js.JS_Call(engine.ctx, engine.driver, engine.driver, 0, null);
    defer js.JS_FreeValue(engine.ctx, value);
    try engine.heap.check();
    if (!js.JS_IsString(value)) return error.ScriptError;
    var len: usize = 0;
    const ptr = js.JS_ToCStringLen2(engine.ctx, &len, value, false) orelse return error.EngineMemory;
    defer js.JS_FreeCString(engine.ctx, ptr);
    if (len > 4 * 1024 * 1024) return error.ScriptLimit;
    const result = try std.json.parseFromSliceLeaky(Result, a, ptr[0..len], .{ .allocate = .alloc_always });
    if (result.calls.len + deliveries.len > 128 or result.content.len > 1024) return error.ScriptLimit;
    return result;
}

const Budget = struct {
    ticks: usize = 0,
    heap: Heap = .{},

    fn interrupt(_: ?*js.JSContext, ptr: ?*anyopaque) callconv(.c) c_int {
        const self: *Budget = @ptrCast(@alignCast(ptr.?));
        self.ticks +|= 32;
        return @intFromBool(self.ticks >= budget_limit);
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
        js.JS_SetMemoryLimit(rt, 64 * 1024 * 1024);
        js.JS_SetMaxStackSize(rt, 512 * 1024);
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

    fn drain(self: Engine, budget: *Budget) !void {
        var ctx: ?*js.JSContext = null;
        while (js.JS_IsJobPending(self.runtime)) {
            budget.ticks += 1;
            if (budget.ticks >= budget_limit) return error.ScriptLimit;
            const result = js.JS_ExecutePendingJob(self.runtime, &ctx);
            try self.heap.check();
            if (result != 1) return error.ScriptError;
        }
        if (budget.ticks >= budget_limit) return error.ScriptLimit;
    }
};
const budget_limit = 32768;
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
        const raw = std.c.realloc(base, n) orelse blk: {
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

test "a fresh VM replays deliveries in completion order and preserves promise array order" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const input: Input = .{
        .code =
        \\const a=tools.api.get({z:0,a:1}), b=tools.api.get({x:2});
        \\const first=await Promise.race([a,b]);
        \\store("result",await Promise.all([a,b]));
        \\return [Date.now(),first,load("result")];
        ,
        .directory =
        \\[{"name":"api.get"}]
        ,
        .now = 42,
        .seed = 2,
        .store = "{}",
    };
    const calls = (try run(a, input, &.{})).calls;
    try t.expectEqual(2, calls.len);
    try t.expectEqualStrings("{\"a\":1,\"z\":0}", calls[0].args);
    const deliveries = [_]Delivery{
        .{ .call = calls[1], .ticket = .{ .id = @fromBackingInt(3) }, .status = .completed, .value = "2" },
        .{ .call = calls[0], .ticket = .{ .id = @fromBackingInt(2) }, .status = .completed, .value = "1" },
    };
    const result = try run(a, input, &deliveries);
    try t.expectEqualStrings("[42,2,[1,2]]", result.content[0].text.?);
    try t.expectEqualStrings("{\"result\":[1,2]}", result.store.?);
}

test "CPU and promise loops terminate and unfinished work cannot escape" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var input: Input = .{ .code = "await new Promise(()=>{})", .directory = "[]", .store = "{}", .now = 5, .seed = 42 };
    try t.expect((try run(a, input, &.{})).failure != null);
    for ([_]Text{ "while(true){}", "while(true)await 1" }) |source| {
        input.code = source;
        try t.expectError(error.ScriptLimit, run(a, input, &.{}));
    }
}

test "store copies, UTF-8 key order, explicit null, deletion and failed writes" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const result = try run(arena.allocator(), .{ .now = 0, .seed = 1, .directory = "[]", .store = "{}", .code =
        \\store("b",null);
        \\store("a",{n:1});
        \\const copy=load("a"); copy.n=2;
        \\text([keys(),load("a").n,load("b")]);
        \\for(const v of [Promise.resolve(0), Infinity, "x".repeat(262145), ()=>{}]){
        \\  try { store("a",v); throw "unexpected"; } catch(e) { if(e==="unexpected") throw e; }
        \\}
        \\store("b",undefined);
        \\return [load("b")===undefined,keys(),load("a").n];
    }, &.{});
    try t.expectEqualStrings("[[\"a\",\"b\"],1,null]", result.content[0].text.?);
    try t.expectEqualStrings("[true,[\"a\"],1]", result.content[1].text.?);
    try t.expectEqualStrings("{\"a\":{\"n\":1}}", result.store.?);
}

test "script replay has deterministic clock and random input without native services" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const input: Input = .{ .code = "return [Date.now(),+new Date(),typeof fetch,typeof process,Math.random()]", .now = 404, .seed = 77, .directory = "[]", .store = "{}" };
    const first = (try run(a, input, &.{})).content[0].text.?;
    try t.expect(std.mem.startsWith(u8, first, "[404,404,\"undefined\",\"undefined\",0."));
    try t.expectEqualStrings(first, (try run(a, input, &.{})).content[0].text.?);
}
