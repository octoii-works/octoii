//! The only pointer boundary for C and WASI hosts. No process-wide session table.
const std = @import("std");
const api = @import("octoii_core").embedding;
const Session = api.Session;
const gpa = std.heap.c_allocator;
const wasm = @import("builtin").target.cpu.arch.isWasm();
const Status = enum(u32) { ok, argument, version, invalid, busy, memory, limit, output_pending, storage_error };

fn status(err: anyerror) Status {
    return switch (err) {
        error.VersionMismatch, error.UnsupportedVersion => .version,
        error.OutOfMemory => .memory,
        error.Busy => .busy,
        error.OutputPending => .output_pending,
        error.NoPendingOutput => .argument,
        error.HistoryLimit, error.MessageTooLarge, error.InputTooLarge, error.ScriptLimit => .limit,
        error.Corrupt, error.Conflict, error.WrongThread, error.StorageUnavailable => .storage_error,
        else => .invalid,
    };
}

fn valid(ptr: usize, len: usize) bool {
    if (ptr == 0 or len == 0) return false;
    const capacity: u64 = if (wasm) @as(u64, @wasmMemorySize(0)) * 65536 else std.math.maxInt(usize);
    return ptr <= capacity and len <= capacity - ptr;
}

fn handle(addr: usize) ?*Session {
    if (addr % @alignOf(Session) != 0 or !valid(addr, @sizeOf(Session))) return null;
    return @ptrFromInt(addr);
}

export fn octoii_abi_version() u32 {
    return api.abi_version;
}
export fn octoii_wire_version() u32 {
    return api.wire_version;
}
export fn octoii_storage_version() u32 {
    return api.storage_version;
}

export fn octoii_alloc(len: usize) ?[*]u8 {
    if (len == 0 or len > api.max_frame) return null;
    return (gpa.alloc(u8, len) catch return null).ptr;
}
export fn octoii_free(addr: usize, len: usize) void {
    if (len <= api.max_frame and valid(addr, len)) gpa.free(@as([*]u8, @ptrFromInt(addr))[0..len]);
}

export fn octoii_create(version: u32, addr: usize, len: usize, dest: usize) Status {
    if (!valid(dest, @sizeOf(usize)) or dest % @alignOf(usize) != 0) return .argument;
    const result: *?*Session = @ptrFromInt(dest);
    result.* = null;
    if (version != api.abi_version) return .version;
    if (!valid(addr, len)) return .argument;
    if (len > 4 * 1024 * 1024) return .limit;
    result.* = Session.create(gpa, @as([*]const u8, @ptrFromInt(addr))[0..len]) catch |err| return status(err);
    return .ok;
}

export fn octoii_step(addr: usize, data: usize, len: usize) Status {
    const session = handle(addr) orelse return .argument;
    if (!valid(data, len)) return .argument;
    if (len > api.max_frame) return .limit;
    session.step(@as([*]const u8, @ptrFromInt(data))[0..len]) catch |err| return status(err);
    return .ok;
}
export fn octoii_retry_output(addr: usize) Status {
    const session = handle(addr) orelse return .argument;
    session.retry() catch |err| return status(err);
    return .ok;
}
export fn octoii_fork(addr: usize, parent: usize, timestamp: u64) Status {
    const session = handle(addr) orelse return .argument;
    session.forkFrom(handle(parent) orelse return .argument, timestamp) catch |err| return status(err);
    return .ok;
}

fn slot(addr: usize, index: usize) ?[]const u8 {
    const session = handle(addr) orelse return null;
    if (index == 0) return session.bytes;
    if (index > session.files.len) return null;
    return session.files[index - 1].bytes;
}
export fn octoii_data(addr: usize, index: usize) ?[*]const u8 {
    const data = slot(addr, index) orelse return null;
    return if (data.len == 0) null else data.ptr;
}
export fn octoii_len(addr: usize, index: usize) usize {
    return (slot(addr, index) orelse return 0).len;
}
export fn octoii_destroy(addr: usize) void {
    if (handle(addr)) |s| s.destroy();
}
