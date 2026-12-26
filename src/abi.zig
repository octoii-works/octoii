//! Shared native and WASI boundary. Host pointers are never retained.
const std = @import("std");
const api = @import("octoii").embedding;
const gpa = std.heap.c_allocator;
const version = 1;
const Handle = api.Handle;
const Status = enum(c_int) { ok = 0, invalid_argument = 1, incompatible = 2, invalid_event = 3, invalid_snapshot = 4, allocation_failed = 5, busy = 6, limit = 7, capability = 8 };
const wasm = @import("builtin").cpu.arch == .wasm32;

fn range(addr: usize, len: usize) bool {
    if (addr == 0 or len == 0) return false;
    if (comptime wasm) {
        const capacity: u64 = @as(u64, @wasmMemorySize(0)) * 65536;
        return addr <= capacity and len <= capacity - addr;
    }
    return len <= std.math.maxInt(usize) - addr;
}

fn get(ptr: ?*Handle) ?*Handle {
    const addr = @intFromPtr(ptr);
    if (!range(addr, @sizeOf(Handle)) or addr % @alignOf(Handle) != 0) return null;
    return ptr;
}

fn status(err: anyerror, fallback: Status) Status {
    return switch (err) {
        error.OutOfMemory => .allocation_failed,
        error.UnsupportedVersion, error.BindingMismatch => .incompatible,
        error.Busy, error.AlreadyStarted => .busy,
        error.InvalidLength, error.OutputLimit, error.CheckpointTooLarge, error.PageTooLarge => .limit,
        error.UnsupportedCapability => .capability,
        else => fallback,
    };
}

export fn octoii_abi_version() u32 {
    return version;
}
export fn octoii_wire_version() u32 {
    return api.wire_version;
}
export fn octoii_create(abi: u32, input: ?[*]const u8, n: usize, out: ?*?*Handle) Status {
    if (!range(@intFromPtr(out), @sizeOf(?*Handle)) or @intFromPtr(out) % @alignOf(?*Handle) != 0) return .invalid_argument;
    out.?.* = null;
    if (abi != version) return .incompatible;
    if (!range(@intFromPtr(input), n)) return .invalid_argument;
    if (n > api.max_input) return .limit;
    const h = gpa.create(Handle) catch return .allocation_failed;
    h.* = Handle.init(gpa, input.?[0..n]) catch |err| {
        gpa.destroy(h);
        return status(err, .invalid_argument);
    };
    out.?.* = h;
    return .ok;
}

fn dispatch(ptr: ?*Handle, wire: u32, format: u32, input: ?[*]const u8, n: usize, restore: bool) Status {
    const h = get(ptr) orelse return .invalid_argument;
    if (wire != api.wire_version) return .incompatible;
    const encoding: api.Format = switch (format) {
        1 => .json,
        2 => .cbor,
        else => return .incompatible,
    };
    if (!range(@intFromPtr(input), n)) return .invalid_argument;
    if (n > api.max_image) return .limit;
    if (restore) h.restore(input.?[0..n], encoding) catch |err| return status(err, .invalid_snapshot) else h.step(input.?[0..n], encoding) catch |err| return status(err, .invalid_event);
    return .ok;
}

export fn octoii_step(ptr: ?*Handle, wire: u32, format: u32, input: ?[*]const u8, n: usize) Status {
    return dispatch(ptr, wire, format, input, n, false);
}
export fn octoii_restore(ptr: ?*Handle, wire: u32, format: u32, input: ?[*]const u8, n: usize) Status {
    return dispatch(ptr, wire, format, input, n, true);
}
fn data(ptr: ?*Handle, kind: u32) []const u8 {
    const h = get(ptr) orelse return "";
    return switch (kind) {
        1 => h.output,
        2 => h.image,
        else => "",
    };
}
export fn octoii_data(ptr: ?*Handle, kind: u32) ?[*]const u8 {
    const bytes = data(ptr, kind);
    return if (bytes.len == 0) null else bytes.ptr;
}
export fn octoii_size(ptr: ?*Handle, kind: u32) usize {
    return data(ptr, kind).len;
}
export fn octoii_status(ptr: ?*Handle) c_int {
    const h = get(ptr) orelse return -1;
    return switch (h.status) {
        .idle => 0,
        .running => 1,
        .waiting => 2,
    };
}
export fn octoii_turn(ptr: ?*Handle) u64 {
    return (get(ptr) orelse return 0).turn;
}
export fn octoii_destroy(ptr: ?*Handle) void {
    const h = get(ptr) orelse return;
    h.deinit();
    gpa.destroy(h);
}

export fn octoii_alloc(n: usize) ?[*]u8 {
    if (n == 0 or n > api.max_image) return null;
    return (gpa.alloc(u8, n) catch return null).ptr;
}
export fn octoii_free(ptr: ?[*]u8, n: usize) void {
    if (range(@intFromPtr(ptr), n) and n <= api.max_image) gpa.free(ptr.?[0..n]);
}
