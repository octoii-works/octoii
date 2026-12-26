//! Standalone QuickJS-ng capability probe. Only runs fixed, trusted fixtures.
const std = @import("std");
const js = @import("qjs");
const wasi = @import("builtin").os.tag == .wasi;

extern "c" fn malloc_usable_size(ptr: ?*const anyopaque) usize;

// Track the maximum live allocator bytes observed at the QuickJS boundary.
// This excludes the Zig host, Wasm stack, and transient libc internals.
const Meter = struct {
    live: usize = 0,
    peak: usize = 0,

    const functions = js.JSMallocFunctions{
        .js_malloc = alloc,
        .js_calloc = calloc,
        .js_realloc = resize,
        .js_free = free,
        .js_malloc_usable_size = size,
    };

    fn size(ptr: ?*const anyopaque) callconv(.c) usize {
        if (ptr == null) return 0;
        if (@import("builtin").os.tag.isDarwin()) return std.c.malloc_size(ptr);
        return malloc_usable_size(ptr);
    }

    fn track(ctx: ?*anyopaque, old: usize, ptr: ?*anyopaque) ?*anyopaque {
        const self: *Meter = @ptrCast(@alignCast(ctx.?));
        self.live = self.live - old + size(ptr);
        self.peak = @max(self.live, self.peak);
        return ptr;
    }

    fn alloc(ctx: ?*anyopaque, len: usize) callconv(.c) ?*anyopaque {
        return track(ctx, 0, std.c.malloc(len));
    }

    fn calloc(ctx: ?*anyopaque, count: usize, len: usize) callconv(.c) ?*anyopaque {
        return track(ctx, 0, std.c.calloc(count, len));
    }

    fn free(ctx: ?*anyopaque, ptr: ?*anyopaque) callconv(.c) void {
        _ = track(ctx, size(ptr), null);
        std.c.free(ptr);
    }

    fn resize(ctx: ?*anyopaque, ptr: ?*anyopaque, len: usize) callconv(.c) ?*anyopaque {
        if (len == 0) {
            free(ctx, ptr);
            return null;
        }
        const old = size(ptr);
        return track(ctx, old, std.c.realloc(ptr, len) orelse return null);
    }
};

const Engine = struct {
    rt: *js.JSRuntime,
    ctx: *js.JSContext,

    fn init(meter: *Meter) !Engine {
        const rt = js.JS_NewRuntime2(&Meter.functions, meter) orelse return error.RuntimeInit;
        errdefer js.JS_FreeRuntime(rt);
        js.JS_SetMemoryLimit(rt, 4 * 1024 * 1024);
        js.JS_SetMaxStackSize(rt, 256 * 1024);
        js.JS_SetCanBlock(rt, false);
        const ctx = js.JS_NewContext(rt) orelse return error.ContextInit;
        return .{ .rt = rt, .ctx = ctx };
    }

    fn deinit(self: Engine) void {
        js.JS_FreeContext(self.ctx);
        js.JS_FreeRuntime(self.rt);
    }

    fn eval(self: Engine, code: [:0]const u8) js.JSValue {
        return js.JS_Eval(self.ctx, code.ptr, code.len, "probe.js", js.JS_EVAL_TYPE_GLOBAL);
    }

    fn drain(self: Engine) !void {
        var context: ?*js.JSContext = null;
        for (0..64) |_| {
            switch (js.JS_ExecutePendingJob(self.rt, &context)) {
                0 => return,
                1 => continue,
                else => return error.JobFailed,
            }
        }
        return error.JobBudget;
    }
};

const script =
    \\const pending = [];
    \\const read = path => new Promise(resolve => pending.push({path, resolve}));
    \\(async () => {
    \\  const a = read("a"), b = read("b");
    \\  const first = await Promise.race([a, b]);
    \\  const both = await Promise.all([a, b]);
    \\  return first * 100 + both[0] * 10 + both[1];
    \\})()
;

const Delivery = struct { id: u8, value: i32 };

fn settle(engine: Engine, promise: js.JSValue, delivery: Delivery) !void {
    if (js.JS_PromiseState(engine.ctx, promise) != js.JS_PROMISE_PENDING) return error.ExpectedPending;
    const path: u8 = switch (delivery.id) {
        0 => 'a',
        1 => 'b',
        else => return error.InvalidDelivery,
    };
    var buf: [128]u8 = undefined;
    const source = try std.mem.printSentinel(&buf, "if (pending[{d}].path !== '{c}') throw Error(); pending[{d}].resolve({d})", .{ delivery.id, path, delivery.id, delivery.value }, 0);
    const value = engine.eval(source);
    defer js.JS_FreeValue(engine.ctx, value);
    if (js.JS_IsException(value)) return error.SettlementFailed;
    try engine.drain();
}

// Stop after B on the first run. The second run starts in a fresh runtime,
// settles B from its record, then delivers A for the first time.
fn run(meter: *Meter, io: std.Io, init_ns: *i96, saved: ?Delivery) !Delivery {
    const start = std.Io.Clock.awake.now(io);
    const engine = try Engine.init(meter);
    defer engine.deinit();
    init_ns.* = std.Io.Clock.awake.now(io).nanoseconds - start.nanoseconds;
    const promise = engine.eval(script);
    defer js.JS_FreeValue(engine.ctx, promise);
    try engine.drain();
    const first = saved orelse Delivery{ .id = 1, .value = 2 };
    try settle(engine, promise, first);
    if (js.JS_PromiseState(engine.ctx, promise) != js.JS_PROMISE_PENDING) return error.ExpectedPending;
    if (saved == null) return first;
    try settle(engine, promise, .{ .id = 0, .value = 1 });
    if (js.JS_PromiseState(engine.ctx, promise) != js.JS_PROMISE_FULFILLED) return error.NotFulfilled;
    const result = js.JS_PromiseResult(engine.ctx, promise);
    defer js.JS_FreeValue(engine.ctx, result);
    var number: i32 = 0;
    if (js.JS_ToInt32(engine.ctx, &number, result) != 0 or number != 212) return error.OrderMismatch;
    return first;
}

fn interrupt(_: ?*js.JSContext, raw: ?*anyopaque) callconv(.c) c_int {
    const count: *usize = @ptrCast(@alignCast(raw.?));
    count.* += 1;
    return @intFromBool(count.* >= 8);
}

fn limits(meter: *Meter) !void {
    var count: usize = 0;
    const engine = try Engine.init(meter);
    defer engine.deinit();
    js.JS_SetInterruptHandler(engine.rt, interrupt, &count);
    const loop = engine.eval("for (;;) {}");
    defer js.JS_FreeValue(engine.ctx, loop);
    if (!js.JS_IsException(loop) or count < 8) return error.NotInterrupted;
    js.JS_FreeValue(engine.ctx, js.JS_GetException(engine.ctx));
    js.JS_SetInterruptHandler(engine.rt, null, null);
    const allocation = "new ArrayBuffer(8 * 1024 * 1024)";
    const large = engine.eval(allocation);
    defer js.JS_FreeValue(engine.ctx, large);
    if (!js.JS_IsException(large)) return error.MemoryLimitIgnored;
    js.JS_FreeValue(engine.ctx, js.JS_GetException(engine.ctx));
    js.JS_SetMemoryLimit(engine.rt, 16 * 1024 * 1024);
    const control = engine.eval(allocation);
    defer js.JS_FreeValue(engine.ctx, control);
    if (js.JS_IsException(control)) return error.ControlAllocationFailed;
}

pub fn main(init: std.process.Init) !void {
    var meter: Meter = .{};
    var startup: i96 = 0;
    const records = try run(&meter, init.io, &startup, null);
    if (meter.live != 0) return error.Leak;
    const start = std.Io.Clock.awake.now(init.io);
    var replay_init: i96 = 0;
    const replayed = try run(&meter, init.io, &replay_init, records);
    const elapsed = std.Io.Clock.awake.now(init.io).nanoseconds - start.nanoseconds;
    if (!std.meta.eql(records, replayed)) return error.ReplayMismatch;
    if (meter.live != 0) return error.Leak;
    var control_meter: Meter = .{};
    try limits(&control_meter);
    if (control_meter.live != 0) return error.Leak;
    var buf: [256]u8 = undefined;
    const line = try std.mem.print(&buf, "{s}: init_ns={d} replay_ns={d} peak_allocator_bytes={d} live_bytes={d} result=212 limits=ok\n", .{
        if (wasi) "wasi" else "native", startup, elapsed, meter.peak, meter.live,
    });
    try std.Io.File.stdout().writeStreamingAll(init.io, line);
}
