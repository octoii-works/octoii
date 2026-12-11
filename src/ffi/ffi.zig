//! RFC-0005 C ABI Implementation (`include/octoii.h`, `OCTOII_ABI_VERSION = 1`).
//!
//! Exports all 51 `octoii_*` symbols for `liboctoii.a` / Apple Swift bindings:
//! - Strict `comptime` layout & constant assertions against `@import("octoii_c")`
//! - `ClientCore` atomic ref-counting shared across all 5 opaque handle types so callers
//!   may tear down `OctoiiClient` / `OctoiiNode` / `OctoiiSession` / `OctoiiTerminal` /
//!   `OctoiiEventStream` in arbitrary order with zero UAF
//! - `std.heap.c_allocator` + NUL-terminated strings paired with `octoii_string_free()` and
//!   length-tracked binary slices paired with `octoii_bytes_free()`
//! - Thread-local 1024-byte `tls_last_error` (zero TLS heap allocations)
//! - Dedicated background callback pump thread on `OctoiiTerminal` for 120Hz binary streaming,
//!   strictly joined before handle deallocation.

const std = @import("std");
pub const c = @import("octoii_c");

const cli_common = @import("../cli/common.zig");
const client_mod = @import("../client/root.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");
const protocol = @import("../protocol/root.zig");
const sandbox = @import("../sandbox/root.zig");
const stream = @import("../stream/root.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

pub const ABI_VERSION: u32 = 1;
pub const OCTOII_VERSION_STR: [:0]const u8 = "0.1.0";
const MAX_LAST_ERROR_BYTES: usize = 1023;
const ffi_gpa: std.mem.Allocator = std.heap.c_allocator;

pub const OctoiiStatus = enum(c_uint) {
    ok = 0,
    eperm = 1,
    enoent = 2,
    eexist = 3,
    ebusy = 4,
    edeadlk = 5,
    enospc = 6,
    etimedout = 7,
    erev_conflict = 8,
    einternal = 9,
    invalid_argument = 10,
    connect_failed = 11,
    closed = 12,
    handshake_rejected = 13,
    protocol_error = 14,
    out_of_memory = 15,
};

pub const OctoiiTerminalCallbacks = extern struct {
    ctx: ?*anyopaque = null,
    on_output: ?*const fn (ctx: ?*anyopaque, bytes: [*]const u8, len: usize, seq: u64) callconv(.c) void = null,
    on_osc: ?*const fn (
        ctx: ?*anyopaque,
        kind: [*]const u8,
        kind_len: usize,
        payload_json: [*]const u8,
        payload_len: usize,
        seq: u64,
    ) callconv(.c) void = null,
    on_size_owner: ?*const fn (ctx: ?*anyopaque, snapshot_json: [*]const u8, snapshot_len: usize) callconv(.c) void = null,
    on_exit: ?*const fn (
        ctx: ?*anyopaque,
        has_code: u8,
        code: i32,
        reason: [*]const u8,
        reason_len: usize,
    ) callconv(.c) void = null,
};

comptime {
    if (c.OCTOII_ABI_VERSION != ABI_VERSION) @compileError("OCTOII_ABI_VERSION mismatch");
    if (@sizeOf(OctoiiStatus) != @sizeOf(c.OctoiiStatus)) @compileError("OctoiiStatus size mismatch");
    if (@backingInt(OctoiiStatus.ok) != c.OCTOII_OK) @compileError("OCTOII_OK mismatch");
    if (@backingInt(OctoiiStatus.eperm) != c.OCTOII_EPERM) @compileError("OCTOII_EPERM mismatch");
    if (@backingInt(OctoiiStatus.enoent) != c.OCTOII_ENOENT) @compileError("OCTOII_ENOENT mismatch");
    if (@backingInt(OctoiiStatus.eexist) != c.OCTOII_EEXIST) @compileError("OCTOII_EEXIST mismatch");
    if (@backingInt(OctoiiStatus.ebusy) != c.OCTOII_EBUSY) @compileError("OCTOII_EBUSY mismatch");
    if (@backingInt(OctoiiStatus.edeadlk) != c.OCTOII_EDEADLK) @compileError("OCTOII_EDEADLK mismatch");
    if (@backingInt(OctoiiStatus.enospc) != c.OCTOII_ENOSPC) @compileError("OCTOII_ENOSPC mismatch");
    if (@backingInt(OctoiiStatus.etimedout) != c.OCTOII_ETIMEDOUT) @compileError("OCTOII_ETIMEDOUT mismatch");
    if (@backingInt(OctoiiStatus.erev_conflict) != c.OCTOII_EREV_CONFLICT) @compileError("OCTOII_EREV_CONFLICT mismatch");
    if (@backingInt(OctoiiStatus.einternal) != c.OCTOII_EINTERNAL) @compileError("OCTOII_EINTERNAL mismatch");
    if (@backingInt(OctoiiStatus.invalid_argument) != c.OCTOII_INVALID_ARGUMENT) @compileError("OCTOII_INVALID_ARGUMENT mismatch");
    if (@backingInt(OctoiiStatus.connect_failed) != c.OCTOII_CONNECT_FAILED) @compileError("OCTOII_CONNECT_FAILED mismatch");
    if (@backingInt(OctoiiStatus.closed) != c.OCTOII_CLOSED) @compileError("OCTOII_CLOSED mismatch");
    if (@backingInt(OctoiiStatus.handshake_rejected) != c.OCTOII_HANDSHAKE_REJECTED) @compileError("OCTOII_HANDSHAKE_REJECTED mismatch");
    if (@backingInt(OctoiiStatus.protocol_error) != c.OCTOII_PROTOCOL_ERROR) @compileError("OCTOII_PROTOCOL_ERROR mismatch");
    if (@backingInt(OctoiiStatus.out_of_memory) != c.OCTOII_OUT_OF_MEMORY) @compileError("OCTOII_OUT_OF_MEMORY mismatch");

    if (@sizeOf(OctoiiTerminalCallbacks) != @sizeOf(c.OctoiiTerminalCallbacks)) {
        @compileError("OctoiiTerminalCallbacks size mismatch");
    }
    if (@alignOf(OctoiiTerminalCallbacks) != @alignOf(c.OctoiiTerminalCallbacks)) {
        @compileError("OctoiiTerminalCallbacks align mismatch");
    }
    if (@offsetOf(OctoiiTerminalCallbacks, "ctx") != @offsetOf(c.OctoiiTerminalCallbacks, "ctx")) {
        @compileError("OctoiiTerminalCallbacks.ctx offset mismatch");
    }
    if (@offsetOf(OctoiiTerminalCallbacks, "on_output") != @offsetOf(c.OctoiiTerminalCallbacks, "on_output")) {
        @compileError("OctoiiTerminalCallbacks.on_output offset mismatch");
    }
    if (@offsetOf(OctoiiTerminalCallbacks, "on_osc") != @offsetOf(c.OctoiiTerminalCallbacks, "on_osc")) {
        @compileError("OctoiiTerminalCallbacks.on_osc offset mismatch");
    }
    if (@offsetOf(OctoiiTerminalCallbacks, "on_size_owner") != @offsetOf(c.OctoiiTerminalCallbacks, "on_size_owner")) {
        @compileError("OctoiiTerminalCallbacks.on_size_owner offset mismatch");
    }
    if (@offsetOf(OctoiiTerminalCallbacks, "on_exit") != @offsetOf(c.OctoiiTerminalCallbacks, "on_exit")) {
        @compileError("OctoiiTerminalCallbacks.on_exit offset mismatch");
    }
}

// -------------------------------------------------------------------------
// Thread-local diagnostics & FFI memory allocation helpers
// -------------------------------------------------------------------------

threadlocal var tls_last_error_buf: [MAX_LAST_ERROR_BYTES + 1]u8 = @splat(0);
threadlocal var tls_last_error_len: usize = 0;

fn clearLastError() void {
    tls_last_error_len = 0;
    tls_last_error_buf[0] = 0;
}

fn setLastError(msg: []const u8) void {
    const n = @min(msg.len, MAX_LAST_ERROR_BYTES);
    for (msg[0..n], 0..) |ch, i| {
        tls_last_error_buf[i] = if (ch == 0) ' ' else ch;
    }
    tls_last_error_buf[n] = 0;
    tls_last_error_len = n;
}

fn failStatus(status: OctoiiStatus, msg: []const u8) OctoiiStatus {
    setLastError(msg);
    return status;
}

fn mapError(cli: ?*client_mod.OctoiiClient, err: anyerror, connect_phase: bool) OctoiiStatus {
    if (cli) |cl| {
        if (cl.lastKernelError(ffi_gpa) catch null) |kerr| {
            defer ffi_gpa.free(kerr.message);
            setLastError(kerr.message);
        } else {
            setLastError(@errorName(err));
        }
    } else {
        setLastError(@errorName(err));
    }

    return switch (err) {
        error.Eperm, error.AccessDenied => .eperm,
        error.Enoent, error.FileNotFound => .enoent,
        error.Eexist, error.PathAlreadyExists => .eexist,
        error.Ebusy => .ebusy,
        error.Edeadlk => .edeadlk,
        error.Enospc, error.QuotaExceeded => .enospc,
        error.Etimedout, error.Timeout => .etimedout,
        error.ErevConflict => .erev_conflict,
        error.InvalidArgument,
        error.InvalidLength,
        error.InvalidHex,
        error.PathTooLong,
        error.InvalidMountSpec,
        error.NotDir,
        error.IsDir,
        error.BadPathName,
        error.SyntaxError,
        error.UnexpectedToken,
        error.InvalidCharacter,
        error.InvalidNumber,
        error.InvalidEnumTag,
        error.DuplicateField,
        error.UnknownField,
        error.MissingField,
        error.LengthMismatch,
        error.Overflow,
        error.UnexpectedEndOfInput,
        error.BufferUnderrun,
        error.InvalidUtf8,
        => .invalid_argument,
        error.ConnectFailed => .connect_failed,
        error.ConnectionClosed => .closed,
        error.HandshakeRejected, error.UnsupportedProtocolVersion => .handshake_rejected,
        error.ProtocolError,
        error.FrameTooLarge,
        error.UnexpectedEof,
        error.TrailingBytes,
        error.IndefiniteLengthUnsupported,
        error.ReservedAdditionalInfo,
        error.UnsupportedMajorType,
        error.UnsupportedSimpleValue,
        error.IntegerOverflow,
        error.InvalidNegativeInteger,
        error.MaxDepthExceeded,
        error.TooManyElements,
        error.InputTooLarge,
        error.LengthTooLarge,
        error.DuplicateMapKey,
        error.TypeMismatch,
        error.UnexpectedMapLength,
        error.UnexpectedArrayLength,
        error.MissingRequiredField,
        error.UnknownUnionTag,
        error.InvalidUnionPayload,
        error.InvalidEnumVariant,
        => .protocol_error,
        error.OutOfMemory => .out_of_memory,
        error.TunnelError => if (connect_phase) .connect_failed else .einternal,
        else => if (connect_phase and err == error.IoError) .connect_failed else .einternal,
    };
}

fn allocCString(s: []const u8) error{OutOfMemory}![:0]u8 {
    const out = try ffi_gpa.allocSentinel(u8, s.len, 0);
    for (s, 0..) |ch, i| {
        out[i] = if (ch == 0) ' ' else ch;
    }
    return out;
}

fn allocCBytes(data: []const u8, out_ptr: *?[*]u8, out_len: *usize) error{OutOfMemory}!void {
    if (data.len == 0) {
        out_ptr.* = null;
        out_len.* = 0;
        return;
    }
    const buf = try ffi_gpa.dupe(u8, data);
    out_ptr.* = buf.ptr;
    out_len.* = buf.len;
}

fn cSpanOpt(ptr: ?[*:0]const u8) ?[]const u8 {
    const p = ptr orelse return null;
    return std.mem.span(p);
}

fn cSpanNonEmpty(ptr: ?[*:0]const u8) error{InvalidArgument}![]const u8 {
    const s = cSpanOpt(ptr) orelse return error.InvalidArgument;
    if (s.len == 0) return error.InvalidArgument;
    return s;
}

fn parseOptIdHex(comptime IdT: type, ptr: ?[*:0]const u8) error{InvalidArgument}!?IdT {
    const raw = cSpanOpt(ptr) orelse return null;
    if (raw.len == 0) return null;
    return IdT.fromHex(raw) catch return error.InvalidArgument;
}

fn parseReqIdHex(comptime IdT: type, ptr: ?[*:0]const u8) error{InvalidArgument}!IdT {
    const raw = try cSpanNonEmpty(ptr);
    return IdT.fromHex(raw) catch return error.InvalidArgument;
}

fn parseDigestHex(ptr: ?[*:0]const u8) error{InvalidArgument}![32]u8 {
    const id = try parseReqIdHex(core.Id(32), ptr);
    return id.bytes;
}

// -------------------------------------------------------------------------
// Ref-counted ClientCore and Opaque C Handle Types
// -------------------------------------------------------------------------

const ClientCore = struct {
    io_threaded: std.Io.Threaded,
    refcount: std.atomic.Value(usize),
    client: *client_mod.OctoiiClient,

    fn io(self: *ClientCore) std.Io {
        return self.io_threaded.io();
    }

    fn retain(self: *ClientCore) void {
        _ = self.refcount.fetchAdd(1, .monotonic);
    }

    fn release(self: *ClientCore) void {
        if (self.refcount.fetchSub(1, .acq_rel) == 1) {
            self.client.deinit();
            self.io_threaded.deinit();
            ffi_gpa.destroy(self);
        }
    }
};

pub const OctoiiClient = struct {
    core: *ClientCore,
};

pub const OctoiiNode = struct {
    core: *ClientCore,
};

pub const OctoiiSession = struct {
    core: *ClientCore,
    session_id: core.SessionId,
};

pub const OctoiiTerminal = struct {
    core: *ClientCore,
    proc_inst: core.ProcInstance,
    op_mutex: std.Io.Mutex = .init,
    op_cond: std.Io.Condition = .init,
    handle: ?client_mod.TerminalHandle = null,
    detaching: bool = false,
    pump_thread: ?std.Thread = null,
    callbacks: OctoiiTerminalCallbacks = .{},
};

pub const OctoiiEventStream = struct {
    core: *ClientCore,
    handle: ?client_mod.EventStreamHandle = null,
};

// -------------------------------------------------------------------------
// JSON DTO Helpers
// -------------------------------------------------------------------------

fn stringifyToC(comptime writeFn: anytype, val: anytype) error{OutOfMemory}![:0]u8 {
    var aw: std.Io.Writer.Allocating = .init(ffi_gpa);
    defer aw.deinit();
    var js: std.json.Stringify = .{ .writer = &aw.writer, .options = .{} };
    writeFn(&js, val) catch return error.OutOfMemory;
    return try allocCString(aw.written());
}

fn writeJsonProcInstanceObj(js: *std.json.Stringify, inst: core.ProcInstance) !void {
    try js.beginObject();
    try js.objectField("proc");
    try cli_common.writeProcInstanceJson(js, inst);
    try js.objectField("proc_id");
    try cli_common.writeIdHex(js, inst.proc_id);
    try js.objectField("instance_gen");
    try js.write(inst.instance_gen);
    try js.endObject();
}

fn writeJsonSizeOwner(js: *std.json.Stringify, snap: core.SizeOwnerSnapshot) !void {
    try js.beginObject();
    try js.objectField("owner");
    try cli_common.writeOptIdHex(js, snap.owner);
    try js.objectField("size_epoch");
    try js.write(snap.size_epoch);
    try js.objectField("cols");
    try js.write(snap.size.cols);
    try js.objectField("rows");
    try js.write(snap.size.rows);
    try js.endObject();
}

fn writeJsonNodeInfo(js: *std.json.Stringify, info: protocol.NodeInfo) !void {
    try js.beginObject();
    try js.objectField("node_id");
    try cli_common.writeIdHex(js, info.node_id);
    try js.objectField("name");
    try js.write(info.name);
    try js.objectField("version");
    try js.write(info.version);
    try js.objectField("platform");
    try js.write(info.platform);
    try js.objectField("arch");
    try js.write(info.arch);
    try js.objectField("started_ms");
    try js.write(info.started_ms);
    try js.objectField("capabilities");
    try js.write(info.capabilities.toU8());
    try js.endObject();
}

fn writeJsonNodeMetrics(js: *std.json.Stringify, m: protocol.NodeMetrics) !void {
    try js.beginObject();
    try js.objectField("cpu_permille");
    try js.write(m.cpu_permille);
    try js.objectField("ram_used_bytes");
    try js.write(m.ram_used_bytes);
    try js.objectField("ram_total_bytes");
    try js.write(m.ram_total_bytes);
    try js.objectField("swap_used_bytes");
    try js.write(m.swap_used_bytes);
    try js.objectField("swap_total_bytes");
    try js.write(m.swap_total_bytes);
    try js.objectField("disk_free_bytes");
    try js.write(m.disk_free_bytes);
    try js.objectField("disk_total_bytes");
    try js.write(m.disk_total_bytes);
    try js.objectField("pressure_disk");
    try js.write(@tagName(m.pressure_disk));
    try js.objectField("pressure_memory");
    try js.write(@tagName(m.pressure_memory));
    try js.objectField("pressure_cpu_io");
    try js.write(@tagName(m.pressure_cpu_io));
    try js.objectField("tunnel_path");
    try js.write(@tagName(m.tunnel_path));
    try js.objectField("tunnel_rtt_ms");
    try js.write(m.tunnel_rtt_ms);
    try js.objectField("collected_ms");
    try js.write(m.collected_ms);
    try js.endObject();
}

fn writeJsonNodeSyncStatus(js: *std.json.Stringify, s: protocol.NodeSyncStatus) !void {
    try js.beginObject();
    try js.objectField("local_node");
    try cli_common.writeIdHex(js, s.local_node);
    try js.objectField("latest_seq");
    try js.write(s.latest_seq);
    try js.objectField("peers");
    try js.beginArray();
    for (s.peers) |p| {
        try js.beginObject();
        try js.objectField("peer");
        try cli_common.writeIdHex(js, p.peer);
        try js.objectField("last_synced_seq");
        try js.write(p.last_synced_seq);
        try js.objectField("last_sync_ms");
        try js.write(p.last_sync_ms);
        try js.objectField("pending_events");
        try js.write(p.pending_events);
        try js.objectField("conflict_count");
        try js.write(p.conflict_count);
        try js.endObject();
    }
    try js.endArray();
    try js.endObject();
}

fn writeJsonSessionList(js: *std.json.Stringify, list: []const core.Session) !void {
    try js.beginArray();
    for (list) |s| try cli_common.writeJsonSession(js, s);
    try js.endArray();
}

fn writeJsonProcList(js: *std.json.Stringify, list: []const protocol.ProcView) !void {
    try js.beginArray();
    for (list) |p| try cli_common.writeJsonProc(js, p);
    try js.endArray();
}

fn writeJsonAskList(js: *std.json.Stringify, list: []const core.AskRecord) !void {
    try js.beginArray();
    for (list) |a| try cli_common.writeJsonAskRecord(js, a);
    try js.endArray();
}

fn writeJsonFsMeta(js: *std.json.Stringify, fs_slice: protocol.FileSlice) !void {
    try js.beginObject();
    try js.objectField("path");
    try js.write(fs_slice.path);
    try js.objectField("offset");
    try js.write(fs_slice.offset);
    try js.objectField("total_bytes");
    try js.write(fs_slice.total_bytes);
    try js.objectField("eof");
    try js.write(fs_slice.eof);
    try js.objectField("bytes_read");
    try js.write(fs_slice.data.data.len);
    try js.endObject();
}

fn writeJsonAttachMeta(js: *std.json.Stringify, h: *const client_mod.TerminalHandle) !void {
    try js.beginObject();
    try js.objectField("attachment_id");
    try cli_common.writeIdHex(js, h.attachment_id);
    try js.objectField("cols");
    try js.write(h.checkpoint.cols);
    try js.objectField("rows");
    try js.write(h.checkpoint.rows);
    try js.objectField("cursor_col");
    try js.write(h.checkpoint.cursor_col);
    try js.objectField("cursor_row");
    try js.write(h.checkpoint.cursor_row);
    try js.objectField("modes");
    try js.write(h.checkpoint.modes.toU32());
    try js.objectField("scrollback_total_lines");
    try js.write(h.checkpoint.scrollback_total_lines);
    try js.objectField("size_owner");
    try writeJsonSizeOwner(js, h.initial_size_owner);
    try js.endObject();
}

fn writeJsonHistoryMeta(js: *std.json.Stringify, hp: stream.HistoryPage) !void {
    try js.beginObject();
    try js.objectField("start_line");
    try js.write(hp.start_line);
    try js.objectField("line_count");
    try js.write(hp.line_count);
    try js.objectField("total_lines");
    try js.write(hp.total_lines);
    try js.objectField("has_more");
    try js.write(hp.has_more);
    try js.endObject();
}

fn writeJsonProcRead(js: *std.json.Stringify, snap: core.ProcReadSnapshot) !void {
    try js.beginObject();
    try js.objectField("proc");
    try cli_common.writeProcInstanceJson(js, snap.target);
    try js.objectField("cols");
    try js.write(snap.cols);
    try js.objectField("rows");
    try js.write(snap.rows);
    try js.objectField("in_alt_screen");
    try js.write(snap.in_alt_screen);
    try js.objectField("visible_text");
    try js.write(snap.visible_text);
    try js.objectField("history_tail");
    try js.write(snap.history_tail);
    try js.objectField("last_resume_tool");
    try js.write(snap.last_resume_tool);
    try js.objectField("last_resume_id");
    try js.write(snap.last_resume_id);
    try js.objectField("last_command_output");
    try js.write(snap.last_command_output);
    try js.objectField("last_command_exit_code");
    try js.write(snap.last_command_exit_code);
    try js.objectField("last_region_output");
    try js.write(snap.last_region_output);
    try js.endObject();
}

fn writeJsonGrepReply(js: *std.json.Stringify, rep: protocol.ProcGrepReply) !void {
    try js.beginObject();
    try js.objectField("proc");
    try cli_common.writeProcInstanceJson(js, rep.target);
    try js.objectField("total_matches");
    try js.write(rep.total_matches);
    try js.objectField("matches");
    try js.beginArray();
    for (rep.matches) |m| {
        try js.beginObject();
        try js.objectField("line");
        try js.write(m.line);
        try js.objectField("is_match");
        try js.write(m.is_match);
        try js.objectField("text");
        try js.write(m.text);
        try js.objectField("spans");
        try js.beginArray();
        for (m.spans) |sp| {
            try js.beginObject();
            try js.objectField("start");
            try js.write(sp.start);
            try js.objectField("end");
            try js.write(sp.end);
            try js.endObject();
        }
        try js.endArray();
        try js.endObject();
    }
    try js.endArray();
    try js.endObject();
}

fn writeJsonKernelEvent(js: *std.json.Stringify, ev: core.KernelEvent) !void {
    try js.beginObject();
    try js.objectField("seq");
    try js.write(ev.seq);
    try js.objectField("timestamp_ms");
    try js.write(ev.timestamp_ms);
    try js.objectField("actor");
    try cli_common.writeIdHex(js, ev.actor);
    try js.objectField("session_id");
    try cli_common.writeOptIdHex(js, ev.session_id);
    try js.objectField("kind");
    try js.write(ev.kindName());
    try js.objectField("detail");
    try js.beginObject();
    switch (ev.kind) {
        .session_updated => |su| {
            try js.objectField("session_id");
            try cli_common.writeIdHex(js, su.session_id);
            try js.objectField("rev");
            try js.write(su.rev);
            try js.objectField("status");
            try js.write(su.status.asStr());
        },
        .proc_started => |ps| {
            try js.objectField("proc");
            try cli_common.writeProcInstanceJson(js, ps.instance);
            try js.objectField("session_id");
            try cli_common.writeIdHex(js, ps.session_id);
            try js.objectField("program");
            try js.write(ps.program);
        },
        .proc_activity => |pa| {
            try js.objectField("proc");
            try cli_common.writeProcInstanceJson(js, pa.instance);
            try js.objectField("state");
            try js.write(@tagName(pa.activity));
        },
        .proc_resume_updated => |pr| {
            try js.objectField("proc");
            try cli_common.writeProcInstanceJson(js, pr.instance);
            try js.objectField("tool");
            try js.write(pr.tool);
            try js.objectField("resume_id");
            try js.write(pr.resume_id);
        },
        .proc_exited => |pe| {
            try js.objectField("proc");
            try cli_common.writeProcInstanceJson(js, pe.instance);
            try js.objectField("code");
            try js.write(pe.code);
            try js.objectField("reason");
            try js.write(@tagName(pe.reason));
        },
        .queue_enqueued => |qe| {
            try js.objectField("item_id");
            try cli_common.writeIdHex(js, qe.item_id);
            try js.objectField("target");
            if (qe.target) |t| try cli_common.writeProcInstanceJson(js, t) else try js.write(null);
        },
        .queue_delivered => |qd| {
            try js.objectField("item_id");
            try cli_common.writeIdHex(js, qd.item_id);
            try js.objectField("target");
            try cli_common.writeProcInstanceJson(js, qd.target);
        },
        .ask_opened => |ao| {
            try js.objectField("ask_id");
            try cli_common.writeIdHex(js, ao.ask.id);
            try js.objectField("kind");
            try js.write(ao.ask.kind.asStr());
            try js.objectField("summary");
            try js.write(ao.ask.summary);
        },
        .ask_replied => |ar| {
            try js.objectField("ask_id");
            try cli_common.writeIdHex(js, ar.id);
            try js.objectField("status");
            try js.write(ar.status.asStr());
            try js.objectField("approver");
            try cli_common.writeIdHex(js, ar.approver);
        },
        .artifact_stored => |as| {
            try js.objectField("hash");
            try js.write(as.hash_hex);
            try js.objectField("size_bytes");
            try js.write(as.size_bytes);
            try js.objectField("mime");
            try js.write(as.mime);
        },
        .node_synced => |ns| {
            try js.objectField("peer");
            try cli_common.writeIdHex(js, ns.peer);
            try js.objectField("latest_seq");
            try js.write(ns.latest_seq);
        },
        .node_pressure => |np| {
            try js.objectField("disk");
            try js.write(@tagName(np.disk));
            try js.objectField("memory");
            try js.write(@tagName(np.memory));
            try js.objectField("cpu_io");
            try js.write(@tagName(np.cpu_io));
        },
        .osc7901_message => |om| {
            try js.objectField("proc");
            try cli_common.writeProcInstanceJson(js, om.instance);
            try js.objectField("message_id");
            try js.write(om.message_id);
            try js.objectField("op");
            try js.write(om.op);
            try js.objectField("to");
            try js.write(om.to);
            try js.objectField("body");
            try js.write(om.body);
            try js.objectField("body_ref");
            try js.write(om.body_ref);
        },
    }
    try js.endObject();
    try js.endObject();
}

// -------------------------------------------------------------------------
// Exported C ABI: 0. Version, Diagnostics & Memory
// -------------------------------------------------------------------------

pub export fn octoii_abi_version() u32 {
    return ABI_VERSION;
}

pub export fn octoii_version() [*:0]const u8 {
    return OCTOII_VERSION_STR.ptr;
}

pub export fn octoii_last_error(out_ptr: ?*?[*:0]u8, out_len: ?*usize) void {
    if (out_ptr) |p| p.* = null;
    if (out_len) |l| l.* = 0;

    if (tls_last_error_len == 0) return;

    if (out_ptr) |p| {
        const copy = allocCString(tls_last_error_buf[0..tls_last_error_len]) catch {
            if (out_len) |l| l.* = 0;
            return;
        };
        p.* = copy.ptr;
        if (out_len) |l| l.* = tls_last_error_len;
    } else if (out_len) |l| {
        l.* = tls_last_error_len;
    }
}

pub export fn octoii_bytes_free(ptr: ?[*]u8, len: usize) void {
    const p = ptr orelse return;
    if (len == 0) return;
    ffi_gpa.free(p[0..len]);
}

pub export fn octoii_string_free(ptr: ?[*:0]u8) void {
    const p = ptr orelse return;
    const span = std.mem.span(p);
    ffi_gpa.free(p[0 .. span.len + 1]);
}

// -------------------------------------------------------------------------
// Exported C ABI: 1. OctoiiClient
// -------------------------------------------------------------------------

pub export fn octoii_client_connect_unix(
    socket_path: ?[*:0]const u8,
    client_name_or_null: ?[*:0]const u8,
    out_client: ?*?*OctoiiClient,
) OctoiiStatus {
    clearLastError();
    if (out_client) |oc| oc.* = null else return failStatus(.invalid_argument, "out_client is null");

    const path = cSpanNonEmpty(socket_path) catch return failStatus(.invalid_argument, "invalid socket_path");
    const cname = if (cSpanOpt(client_name_or_null)) |s| (if (s.len > 0) s else "octoii-ffi") else "octoii-ffi";

    const core_ptr = ffi_gpa.create(ClientCore) catch return failStatus(.out_of_memory, "OutOfMemory");
    core_ptr.* = .{
        .io_threaded = .init(ffi_gpa, .{}),
        .refcount = .init(1),
        .client = undefined,
    };
    var owns_uninit_core = true;
    var release_core = false;
    defer {
        if (owns_uninit_core) {
            core_ptr.io_threaded.deinit();
            ffi_gpa.destroy(core_ptr);
        } else if (release_core) {
            core_ptr.release();
        }
    }

    const cl = client_mod.OctoiiClient.connectUnix(core_ptr.io(), ffi_gpa, path, .{
        .client_name = cname,
        .client_version = OCTOII_VERSION_STR,
    }) catch |err| return mapError(null, err, true);
    core_ptr.client = cl;
    owns_uninit_core = false;
    release_core = true;

    const handle = ffi_gpa.create(OctoiiClient) catch return failStatus(.out_of_memory, "OutOfMemory");
    handle.* = .{ .core = core_ptr };
    release_core = false;
    out_client.?.* = handle;
    return .ok;
}

pub export fn octoii_client_connect_quic(
    client_seed_32: ?[*]const u8,
    peer_addr_json: ?[*:0]const u8,
    grant_chain_cbor: ?[*]const u8,
    grant_chain_cbor_len: usize,
    client_name_or_null: ?[*:0]const u8,
    enable_ice: u8,
    out_client: ?*?*OctoiiClient,
) OctoiiStatus {
    clearLastError();
    if (out_client) |oc| oc.* = null else return failStatus(.invalid_argument, "out_client is null");

    const seed_ptr = client_seed_32 orelse return failStatus(.invalid_argument, "client_seed_32 is null");
    const addr_json = cSpanNonEmpty(peer_addr_json) catch return failStatus(.invalid_argument, "invalid peer_addr_json");
    if (grant_chain_cbor_len > protocol.MAX_WIRE_FRAME_BYTES) {
        return failStatus(.invalid_argument, "grant_chain_cbor exceeds 4 MiB limit");
    }
    if (grant_chain_cbor_len > 0 and grant_chain_cbor == null) {
        return failStatus(.invalid_argument, "grant_chain_cbor is null");
    }

    var seed: [32]u8 = seed_ptr[0..32].*;
    defer std.crypto.secureZero(u8, &seed);

    var parsed_grants: ?@import("../cbor/cbor.zig").serde.Parsed([]const core.SignedGrant) = if (grant_chain_cbor_len > 0) blk: {
        const cbor_slice = grant_chain_cbor.?[0..grant_chain_cbor_len];
        const parsed = protocol.wire.ProtocolCodec.decodeExact(
            []const core.SignedGrant,
            ffi_gpa,
            cbor_slice,
            protocol.wire.default_decode_options,
        ) catch |err| return mapError(null, err, false);
        break :blk parsed;
    } else null;
    defer if (parsed_grants) |*pg| pg.deinit();
    const grant_chain: []const core.SignedGrant = if (parsed_grants) |pg| pg.value else &.{};

    const cname = if (cSpanOpt(client_name_or_null)) |s| (if (s.len > 0) s else "octoii-ffi") else "octoii-ffi";

    const core_ptr = ffi_gpa.create(ClientCore) catch return failStatus(.out_of_memory, "OutOfMemory");
    core_ptr.* = .{
        .io_threaded = .init(ffi_gpa, .{}),
        .refcount = .init(1),
        .client = undefined,
    };
    var owns_uninit_core = true;
    var release_core = false;
    defer {
        if (owns_uninit_core) {
            core_ptr.io_threaded.deinit();
            ffi_gpa.destroy(core_ptr);
        } else if (release_core) {
            core_ptr.release();
        }
    }

    const cl = client_mod.OctoiiClient.connectQuic(core_ptr.io(), ffi_gpa, addr_json, .{
        .client_name = cname,
        .client_version = OCTOII_VERSION_STR,
        .grant_chain = grant_chain,
        .secret_seed = seed,
        .enable_ice = enable_ice != 0,
    }) catch |err| return mapError(null, err, true);
    core_ptr.client = cl;
    owns_uninit_core = false;
    release_core = true;

    const handle = ffi_gpa.create(OctoiiClient) catch return failStatus(.out_of_memory, "OutOfMemory");
    handle.* = .{ .core = core_ptr };
    release_core = false;
    out_client.?.* = handle;
    return .ok;
}

pub export fn octoii_client_close(client_handle: ?*OctoiiClient) void {
    const ch = client_handle orelse return;
    ch.core.client.close();
}

pub export fn octoii_client_free(client_handle: ?*OctoiiClient) void {
    const ch = client_handle orelse return;
    ch.core.release();
    ffi_gpa.destroy(ch);
}

pub export fn octoii_client_ping(
    client_handle: ?*OctoiiClient,
    timeout_ms: u64,
    out_rtt_ms: ?*u64,
) OctoiiStatus {
    clearLastError();
    if (out_rtt_ms) |p| p.* = 0;
    const ch = client_handle orelse return failStatus(.invalid_argument, "client is null");

    const eff_timeout: ?u64 = if (timeout_ms == std.math.maxInt(u64)) null else timeout_ms;
    const rtt = ch.core.client.ping(eff_timeout) catch |err| return mapError(ch.core.client, err, false);
    if (out_rtt_ms) |p| p.* = rtt;
    return .ok;
}

pub export fn octoii_client_open_node(
    client_handle: ?*OctoiiClient,
    out_node: ?*?*OctoiiNode,
) OctoiiStatus {
    clearLastError();
    if (out_node) |on| on.* = null else return failStatus(.invalid_argument, "out_node is null");
    const ch = client_handle orelse return failStatus(.invalid_argument, "client is null");

    const node = ffi_gpa.create(OctoiiNode) catch return failStatus(.out_of_memory, "OutOfMemory");
    ch.core.retain();
    node.* = .{ .core = ch.core };
    out_node.?.* = node;
    return .ok;
}

const JsonMountEntry = struct {
    path: []const u8,
    mode: ?[]const u8 = null,
};

pub export fn octoii_client_create_session(
    client_handle: ?*OctoiiClient,
    title_or_null: ?[*:0]const u8,
    cwd: ?[*:0]const u8,
    mounts_json_or_null: ?[*:0]const u8,
    out_session: ?*?*OctoiiSession,
    out_session_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_session) |os| os.* = null;
    if (out_session_json) |oj| oj.* = null;
    const ch = client_handle orelse return failStatus(.invalid_argument, "client is null");

    const cwd_slice = cSpanNonEmpty(cwd) catch return failStatus(.invalid_argument, "cwd is empty or null");
    const title = cSpanOpt(title_or_null) orelse "";

    var arena_state = std.heap.ArenaAllocator.init(ffi_gpa);
    defer arena_state.deinit();
    const arena = arena_state.allocator();

    const cwd_verified = sandbox.verifyMountDir(ch.core.io(), arena, cwd_slice, .read_write) catch |err| {
        return mapError(null, err, false);
    };

    var mounts_list: std.ArrayList(core.VerifiedMount) = .empty;
    if (cSpanOpt(mounts_json_or_null)) |m_json| {
        if (m_json.len > 0) {
            const parsed = std.json.parseFromSliceLeaky([]const JsonMountEntry, arena, m_json, .{}) catch |err| {
                return mapError(null, err, false);
            };
            if (parsed.len > 64) return failStatus(.invalid_argument, "too many mounts");
            for (parsed) |item| {
                if (item.path.len == 0) return failStatus(.invalid_argument, "mount path empty");
                const mode_str = item.mode orelse "ro";
                const mode: core.MountMode = if (std.mem.eql(u8, mode_str, "ro") or std.mem.eql(u8, mode_str, "read_only"))
                    .read_only
                else if (std.mem.eql(u8, mode_str, "rw") or std.mem.eql(u8, mode_str, "read_write"))
                    .read_write
                else
                    return failStatus(.invalid_argument, "invalid mount mode");

                const vm = sandbox.verifyMountDir(ch.core.io(), arena, item.path, mode) catch |err| {
                    return mapError(null, err, false);
                };
                mounts_list.append(arena, vm) catch return failStatus(.out_of_memory, "OutOfMemory");
            }
        }
    }
    if (mounts_list.items.len == 0) {
        mounts_list.append(arena, cwd_verified) catch return failStatus(.out_of_memory, "OutOfMemory");
    }

    var res = ch.core.client.sessionCreate(.{
        .title = title,
        .fs_scope = .{
            .cwd = cwd_verified.path,
            .mounts = mounts_list.items,
        },
    }, null) catch |err| return mapError(ch.core.client, err, false);
    defer res.deinit();

    var json_z: ?[:0]u8 = null;
    defer if (json_z) |jz| ffi_gpa.free(jz);
    if (out_session_json != null) {
        json_z = stringifyToC(cli_common.writeJsonSession, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    }

    if (out_session) |os| {
        const sh = ffi_gpa.create(OctoiiSession) catch return failStatus(.out_of_memory, "OutOfMemory");
        ch.core.retain();
        sh.* = .{
            .core = ch.core,
            .session_id = res.value.id,
        };
        os.* = sh;
    }
    if (out_session_json) |oj| {
        oj.* = json_z.?.ptr;
        json_z = null;
    }
    return .ok;
}

pub export fn octoii_client_open_session(
    client_handle: ?*OctoiiClient,
    session_id_hex: ?[*:0]const u8,
    out_session: ?*?*OctoiiSession,
) OctoiiStatus {
    clearLastError();
    if (out_session) |os| os.* = null else return failStatus(.invalid_argument, "out_session is null");
    const ch = client_handle orelse return failStatus(.invalid_argument, "client is null");

    const sid = parseReqIdHex(core.SessionId, session_id_hex) catch return failStatus(.invalid_argument, "invalid session_id_hex");
    var res = ch.core.client.sessionGet(sid) catch |err| return mapError(ch.core.client, err, false);
    defer res.deinit();

    const sh = ffi_gpa.create(OctoiiSession) catch return failStatus(.out_of_memory, "OutOfMemory");
    ch.core.retain();
    sh.* = .{ .core = ch.core, .session_id = sid };
    out_session.?.* = sh;
    return .ok;
}

pub export fn octoii_client_list_sessions_json(
    client_handle: ?*OctoiiClient,
    include_archived: u8,
    include_deleted: u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const ch = client_handle orelse return failStatus(.invalid_argument, "client is null");

    var res = ch.core.client.sessionList(include_archived != 0, include_deleted != 0) catch |err| {
        return mapError(ch.core.client, err, false);
    };
    defer res.deinit();

    const s = stringifyToC(writeJsonSessionList, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_client_open_terminal(
    client_handle: ?*OctoiiClient,
    proc_id_hex: ?[*:0]const u8,
    instance_gen: u64,
    out_terminal: ?*?*OctoiiTerminal,
) OctoiiStatus {
    clearLastError();
    if (out_terminal) |ot| ot.* = null else return failStatus(.invalid_argument, "out_terminal is null");
    const ch = client_handle orelse return failStatus(.invalid_argument, "client is null");

    const pid = parseReqIdHex(core.ProcId, proc_id_hex) catch return failStatus(.invalid_argument, "invalid proc_id_hex");
    if (instance_gen == 0) return failStatus(.invalid_argument, "instance_gen must be >= 1");

    const term = ffi_gpa.create(OctoiiTerminal) catch return failStatus(.out_of_memory, "OutOfMemory");
    ch.core.retain();
    term.* = .{
        .core = ch.core,
        .proc_inst = .{ .proc_id = pid, .instance_gen = instance_gen },
    };
    out_terminal.?.* = term;
    return .ok;
}

pub export fn octoii_client_watch_events(
    client_handle: ?*OctoiiClient,
    after_seq: u64,
    session_id_hex_or_null: ?[*:0]const u8,
    out_stream: ?*?*OctoiiEventStream,
) OctoiiStatus {
    clearLastError();
    if (out_stream) |os| os.* = null else return failStatus(.invalid_argument, "out_stream is null");
    const ch = client_handle orelse return failStatus(.invalid_argument, "client is null");

    const sid = parseOptIdHex(core.SessionId, session_id_hex_or_null) catch return failStatus(.invalid_argument, "invalid session_id_hex");
    var ev_handle = ch.core.client.eventsWatch(after_seq, sid) catch |err| return mapError(ch.core.client, err, false);
    var owns_ev = true;
    defer if (owns_ev) ev_handle.deinit();

    const stream_obj = ffi_gpa.create(OctoiiEventStream) catch return failStatus(.out_of_memory, "OutOfMemory");
    ch.core.retain();
    stream_obj.* = .{
        .core = ch.core,
        .handle = ev_handle,
    };
    owns_ev = false;
    out_stream.?.* = stream_obj;
    return .ok;
}

// -------------------------------------------------------------------------
// Exported C ABI: 2. OctoiiNode
// -------------------------------------------------------------------------

pub export fn octoii_node_info_json(node: ?*OctoiiNode, out_json: ?*?[*:0]u8) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const nh = node orelse return failStatus(.invalid_argument, "node is null");

    var res = nh.core.client.nodeInfo() catch |err| return mapError(nh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(writeJsonNodeInfo, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_node_metrics_json(node: ?*OctoiiNode, out_json: ?*?[*:0]u8) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const nh = node orelse return failStatus(.invalid_argument, "node is null");

    var res = nh.core.client.nodeMetrics() catch |err| return mapError(nh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(writeJsonNodeMetrics, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_node_sync_status_json(
    node: ?*OctoiiNode,
    session_id_hex_or_null: ?[*:0]const u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const nh = node orelse return failStatus(.invalid_argument, "node is null");

    const sid = parseOptIdHex(core.SessionId, session_id_hex_or_null) catch return failStatus(.invalid_argument, "invalid session_id_hex");
    var res = nh.core.client.nodeSyncStatus(sid) catch |err| return mapError(nh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(writeJsonNodeSyncStatus, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_node_sync_json(
    node: ?*OctoiiNode,
    peer_node_id_hex_or_null: ?[*:0]const u8,
    session_id_hex_or_null: ?[*:0]const u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const nh = node orelse return failStatus(.invalid_argument, "node is null");

    const peer = parseOptIdHex(core.NodeId, peer_node_id_hex_or_null) catch return failStatus(.invalid_argument, "invalid peer_node_id_hex");
    const sid = parseOptIdHex(core.SessionId, session_id_hex_or_null) catch return failStatus(.invalid_argument, "invalid session_id_hex");
    var res = nh.core.client.nodeSync(peer, sid) catch |err| return mapError(nh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(writeJsonNodeSyncStatus, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_node_revoke_grant(
    node: ?*OctoiiNode,
    grant_id_hex: ?[*:0]const u8,
    reason_or_null: ?[*:0]const u8,
) OctoiiStatus {
    clearLastError();
    const nh = node orelse return failStatus(.invalid_argument, "node is null");
    const gid = parseReqIdHex(core.GrantId, grant_id_hex) catch return failStatus(.invalid_argument, "invalid grant_id_hex");
    const reason = cSpanOpt(reason_or_null);

    var res = nh.core.client.grantRevoke(.{ .grant_id = gid }, reason) catch |err| return mapError(nh.core.client, err, false);
    res.deinit();
    return .ok;
}

pub export fn octoii_node_revoke_actor(
    node: ?*OctoiiNode,
    actor_id_hex: ?[*:0]const u8,
    reason_or_null: ?[*:0]const u8,
) OctoiiStatus {
    clearLastError();
    const nh = node orelse return failStatus(.invalid_argument, "node is null");
    const aid = parseReqIdHex(core.ActorId, actor_id_hex) catch return failStatus(.invalid_argument, "invalid actor_id_hex");
    const reason = cSpanOpt(reason_or_null);

    var res = nh.core.client.grantRevoke(.{ .actor_id = aid }, reason) catch |err| return mapError(nh.core.client, err, false);
    res.deinit();
    return .ok;
}

pub export fn octoii_node_list_asks_json(
    node: ?*OctoiiNode,
    session_id_hex_or_null: ?[*:0]const u8,
    pending_only: u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const nh = node orelse return failStatus(.invalid_argument, "node is null");

    const sid = parseOptIdHex(core.SessionId, session_id_hex_or_null) catch return failStatus(.invalid_argument, "invalid session_id_hex");
    const st: ?core.AskStatus = if (pending_only != 0) .pending else null;
    var res = nh.core.client.askList(sid, st) catch |err| return mapError(nh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(writeJsonAskList, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_node_free(node: ?*OctoiiNode) void {
    const nh = node orelse return;
    nh.core.release();
    ffi_gpa.destroy(nh);
}

// -------------------------------------------------------------------------
// Exported C ABI: 3. OctoiiSession
// -------------------------------------------------------------------------

pub export fn octoii_session_get_json(session: ?*OctoiiSession, out_json: ?*?[*:0]u8) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    var res = sh.core.client.sessionGet(sh.session_id) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(cli_common.writeJsonSession, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_update_status_json(
    session: ?*OctoiiSession,
    status: ?[*:0]const u8,
    expected_rev: u64,
    has_expected_rev: u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    const st_str = cSpanNonEmpty(status) catch return failStatus(.invalid_argument, "status is empty or null");
    const st = core.SessionStatus.fromStr(st_str) orelse return failStatus(.invalid_argument, "invalid session status");

    var res = sh.core.client.sessionUpdateStatus(.{
        .session_id = sh.session_id,
        .status = st,
        .expected_rev = if (has_expected_rev != 0) expected_rev else null,
    }) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(cli_common.writeJsonSession, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_update_metadata_json(
    session: ?*OctoiiSession,
    expected_rev: u64,
    title_or_null: ?[*:0]const u8,
    metadata_or_null: ?[*]const u8,
    metadata_len: usize,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    if (metadata_len > protocol.MAX_WIRE_FRAME_BYTES) {
        return failStatus(.invalid_argument, "metadata_len exceeds 4 MiB");
    }
    if (metadata_len > 0 and metadata_or_null == null) {
        return failStatus(.invalid_argument, "metadata_or_null is null");
    }
    const meta_opt: ?protocol.Bytes = if (metadata_or_null) |mp|
        protocol.Bytes.init(mp[0..metadata_len])
    else
        null;

    var res = sh.core.client.sessionUpdateMetadata(.{
        .session_id = sh.session_id,
        .expected_rev = expected_rev,
        .title = cSpanOpt(title_or_null),
        .metadata = meta_opt,
    }) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(cli_common.writeJsonSession, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_delete(
    session: ?*OctoiiSession,
    expected_rev: u64,
    has_expected_rev: u8,
) OctoiiStatus {
    clearLastError();
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    sh.core.client.sessionDelete(
        sh.session_id,
        if (has_expected_rev != 0) expected_rev else null,
    ) catch |err| return mapError(sh.core.client, err, false);
    return .ok;
}

pub export fn octoii_session_fs_read(
    session: ?*OctoiiSession,
    rel_path: ?[*:0]const u8,
    offset: u64,
    max_bytes: u32,
    out_bytes: ?*?[*]u8,
    out_bytes_len: ?*usize,
    out_meta_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_bytes) |ob| ob.* = null;
    if (out_bytes_len) |ol| ol.* = 0;
    if (out_meta_json) |om| om.* = null;
    if (out_bytes != null and out_bytes_len == null) {
        return failStatus(.invalid_argument, "out_bytes_len is null");
    }
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    const path = cSpanNonEmpty(rel_path) catch return failStatus(.invalid_argument, "rel_path is empty or null");

    var res = sh.core.client.fsRead(.{
        .session_id = sh.session_id,
        .path = path,
        .offset = offset,
        .max_bytes = max_bytes,
    }) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    var meta_z: ?[:0]u8 = null;
    defer if (meta_z) |mz| ffi_gpa.free(mz);
    if (out_meta_json != null) {
        meta_z = stringifyToC(writeJsonFsMeta, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    }

    if (out_bytes) |ob| {
        allocCBytes(res.value.data.data, ob, out_bytes_len.?) catch return failStatus(.out_of_memory, "OutOfMemory");
    }
    if (out_meta_json) |om| {
        om.* = meta_z.?.ptr;
        meta_z = null;
    }
    return .ok;
}

pub export fn octoii_session_spawn_proc_json(
    session: ?*OctoiiSession,
    program: ?[*:0]const u8,
    args_json_or_null: ?[*:0]const u8,
    io_mode_or_null: ?[*:0]const u8,
    cols: u16,
    rows: u16,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    const prog = cSpanNonEmpty(program) catch return failStatus(.invalid_argument, "program is empty or null");
    const io_mode: core.ProcIo = if (cSpanOpt(io_mode_or_null)) |m|
        (if (m.len == 0) .pty else core.ProcIo.fromStr(m) orelse return failStatus(.invalid_argument, "invalid io_mode"))
    else
        .pty;

    const pty_size: ?core.PtySize = if (cols == 0 and rows == 0)
        null
    else blk: {
        if (io_mode != .pty) return failStatus(.invalid_argument, "pty size invalid for pipe mode");
        const sz: core.PtySize = .{ .cols = cols, .rows = rows };
        if (!sz.isValid()) return failStatus(.invalid_argument, "pty size out of bounds");
        break :blk sz;
    };

    var args_arena = std.heap.ArenaAllocator.init(ffi_gpa);
    defer args_arena.deinit();
    const args_slice: []const []const u8 = if (cSpanOpt(args_json_or_null)) |aj|
        (if (aj.len > 0)
            std.json.parseFromSliceLeaky([]const []const u8, args_arena.allocator(), aj, .{}) catch |err|
                return mapError(null, err, false)
        else
            &.{})
    else
        &.{};

    const inst = sh.core.client.procSpawn(.{
        .session_id = sh.session_id,
        .io = io_mode,
        .program = prog,
        .args = args_slice,
        .pty_size = pty_size,
    }, null) catch |err| return mapError(sh.core.client, err, false);

    const s = stringifyToC(writeJsonProcInstanceObj, inst) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_list_procs_json(
    session: ?*OctoiiSession,
    include_exited: u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    var res = sh.core.client.procList(sh.session_id, include_exited != 0) catch |err| {
        return mapError(sh.core.client, err, false);
    };
    defer res.deinit();

    const s = stringifyToC(writeJsonProcList, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_queue_send_json(
    session: ?*OctoiiSession,
    target_proc_hex_or_null: ?[*:0]const u8,
    target_gen: u64,
    text: ?[*:0]const u8,
    mode_or_null: ?[*:0]const u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    const text_slice = cSpanOpt(text) orelse return failStatus(.invalid_argument, "text is null");
    if (text_slice.len > core.queue.MAX_QUEUE_TEXT_BYTES) {
        return failStatus(.invalid_argument, "queue text exceeds 64 KiB limit");
    }

    const opt_pid = parseOptIdHex(core.ProcId, target_proc_hex_or_null) catch return failStatus(.invalid_argument, "invalid target_proc_hex");
    const target_inst: ?core.ProcInstance = if (opt_pid) |pid| blk: {
        if (target_gen == 0) return failStatus(.invalid_argument, "target_gen must be >= 1");
        break :blk .{ .proc_id = pid, .instance_gen = target_gen };
    } else null;

    const mode: core.DeliveryMode = if (cSpanOpt(mode_or_null)) |m|
        (if (m.len == 0) .enqueue else core.DeliveryMode.fromStr(m) orelse return failStatus(.invalid_argument, "invalid delivery mode"))
    else
        .enqueue;

    var res = sh.core.client.queueSend(.{
        .session_id = sh.session_id,
        .target = target_inst,
        .text = text_slice,
        .mode = mode,
    }, null) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(cli_common.writeJsonQueueItem, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_reply_ask_json(
    session: ?*OctoiiSession,
    ask_id_hex: ?[*:0]const u8,
    expected_digest_hex: ?[*:0]const u8,
    answer: ?[*:0]const u8,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    const ask_id = parseReqIdHex(core.AskId, ask_id_hex) catch return failStatus(.invalid_argument, "invalid ask_id_hex");
    const digest = parseDigestHex(expected_digest_hex) catch return failStatus(.invalid_argument, "invalid expected_digest_hex");
    const ans = cSpanOpt(answer) orelse return failStatus(.invalid_argument, "answer is null");

    var res = sh.core.client.askReply(ask_id, digest, ans) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(cli_common.writeJsonAskRecord, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_artifact_put(
    session: ?*OctoiiSession,
    mime: ?[*:0]const u8,
    name_or_null: ?[*:0]const u8,
    data: ?[*]const u8,
    data_len: usize,
    out_meta_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_meta_json) |om| om.* = null else return failStatus(.invalid_argument, "out_meta_json is null");
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    const mime_slice = cSpanNonEmpty(mime) catch return failStatus(.invalid_argument, "mime is empty or null");
    if (data_len > core.artifact.MAX_ARTIFACT_BYTES) {
        return failStatus(.enospc, "artifact exceeds 2 MiB limit");
    }
    if (data_len > 0 and data == null) return failStatus(.invalid_argument, "data is null");
    const payload = if (data_len > 0) data.?[0..data_len] else &[_]u8{};

    var res = sh.core.client.artifactPut(
        sh.session_id,
        mime_slice,
        cSpanOpt(name_or_null),
        payload,
        null,
    ) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(cli_common.writeJsonArtifactMeta, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_meta_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_session_artifact_get(
    session: ?*OctoiiSession,
    hash_hex: ?[*:0]const u8,
    out_bytes: ?*?[*]u8,
    out_bytes_len: ?*usize,
    out_meta_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_bytes) |ob| ob.* = null;
    if (out_bytes_len) |ol| ol.* = 0;
    if (out_meta_json) |om| om.* = null;
    if (out_bytes != null and out_bytes_len == null) {
        return failStatus(.invalid_argument, "out_bytes_len is null");
    }
    const sh = session orelse return failStatus(.invalid_argument, "session is null");

    const hex_slice = cSpanNonEmpty(hash_hex) catch return failStatus(.invalid_argument, "hash_hex is empty or null");
    core.artifact.validateArtifactHash(hex_slice) catch return failStatus(.invalid_argument, "invalid hash_hex");

    var res = sh.core.client.artifactGet(sh.session_id, hex_slice) catch |err| return mapError(sh.core.client, err, false);
    defer res.deinit();

    var meta_z: ?[:0]u8 = null;
    defer if (meta_z) |mz| ffi_gpa.free(mz);
    if (out_meta_json != null) {
        meta_z = stringifyToC(cli_common.writeJsonArtifactMeta, res.value.meta) catch return failStatus(.out_of_memory, "OutOfMemory");
    }

    if (out_bytes) |ob| {
        allocCBytes(res.value.bytes, ob, out_bytes_len.?) catch return failStatus(.out_of_memory, "OutOfMemory");
    }
    if (out_meta_json) |om| {
        om.* = meta_z.?.ptr;
        meta_z = null;
    }
    return .ok;
}

pub export fn octoii_session_free(session: ?*OctoiiSession) void {
    const sh = session orelse return;
    sh.core.release();
    ffi_gpa.destroy(sh);
}

// -------------------------------------------------------------------------
// Exported C ABI: 4. OctoiiTerminal
// -------------------------------------------------------------------------

fn terminalPumpMain(self: *OctoiiTerminal) void {
    const h = &(self.handle orelse return);
    while (true) {
        var ev = h.nextEvent(null) catch break orelse break;
        defer ev.deinit();

        switch (ev.kind) {
            .output => |out| {
                if (self.callbacks.on_output) |cb| {
                    const ptr: [*]const u8 = if (out.bytes.len > 0) out.bytes.ptr else "";
                    cb(self.callbacks.ctx, ptr, out.bytes.len, out.seq);
                }
            },
            .osc => |o| {
                if (self.callbacks.on_osc) |cb| {
                    const kp: [*]const u8 = if (o.kind.len > 0) o.kind.ptr else "";
                    const pp: [*]const u8 = if (o.payload_json.len > 0) o.payload_json.ptr else "";
                    cb(self.callbacks.ctx, kp, o.kind.len, pp, o.payload_json.len, o.seq);
                }
            },
            .size_owner => |snap| {
                if (self.callbacks.on_size_owner) |cb| {
                    var aw: std.Io.Writer.Allocating = .init(ffi_gpa);
                    defer aw.deinit();
                    var js: std.json.Stringify = .{ .writer = &aw.writer, .options = .{} };
                    writeJsonSizeOwner(&js, snap) catch continue;
                    const s = aw.written();
                    const ptr: [*]const u8 = if (s.len > 0) s.ptr else "";
                    cb(self.callbacks.ctx, ptr, s.len);
                }
            },
            .exited => |ex| {
                if (self.callbacks.on_exit) |cb| {
                    const reason_str = @tagName(ex.reason);
                    cb(
                        self.callbacks.ctx,
                        if (ex.code != null) 1 else 0,
                        ex.code orelse 0,
                        reason_str.ptr,
                        reason_str.len,
                    );
                }
            },
        }
    }
}

pub export fn octoii_terminal_attach(
    terminal: ?*OctoiiTerminal,
    writable: u8,
    initial_cols: u16,
    initial_rows: u16,
    callbacks_or_null: ?*const OctoiiTerminalCallbacks,
    out_checkpoint_bytes: ?*?[*]u8,
    out_checkpoint_len: ?*usize,
    out_attach_meta_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_checkpoint_bytes) |ob| ob.* = null;
    if (out_checkpoint_len) |ol| ol.* = 0;
    if (out_attach_meta_json) |om| om.* = null;
    if (out_checkpoint_bytes != null and out_checkpoint_len == null) {
        return failStatus(.invalid_argument, "out_checkpoint_len is null");
    }
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");

    const init_size: ?core.PtySize = if (initial_cols == 0 and initial_rows == 0)
        null
    else blk: {
        const sz: core.PtySize = .{ .cols = initial_cols, .rows = initial_rows };
        if (!sz.isValid()) return failStatus(.invalid_argument, "initial pty size out of bounds");
        break :blk sz;
    };

    const role: core.TerminalRole = if (writable != 0) .controller else .observer;

    th.op_mutex.lockUncancelable(th.core.io());
    defer th.op_mutex.unlock(th.core.io());

    if (th.handle != null or th.detaching) return failStatus(.ebusy, "terminal already attached or detaching");

    var handle = th.core.client.terminalAttach(th.proc_inst, role, init_size) catch |err| {
        return mapError(th.core.client, err, false);
    };
    var owns_handle = true;
    defer if (owns_handle) {
        handle.detach() catch {};
        handle.deinit();
    };

    var ck_bytes: ?[]u8 = null;
    defer if (ck_bytes) |b| ffi_gpa.free(b);
    if (out_checkpoint_bytes != null) {
        ck_bytes = handle.checkpoint.decodeViewport(ffi_gpa) catch |err| {
            return mapError(null, err, false);
        };
    }

    var meta_z: ?[:0]u8 = null;
    defer if (meta_z) |mz| ffi_gpa.free(mz);
    if (out_attach_meta_json != null) {
        meta_z = stringifyToC(writeJsonAttachMeta, &handle) catch return failStatus(.out_of_memory, "OutOfMemory");
    }

    th.callbacks = if (callbacks_or_null) |cb| cb.* else .{};
    th.handle = handle;
    owns_handle = false;

    if (callbacks_or_null != null) {
        th.pump_thread = std.Thread.spawn(.{}, terminalPumpMain, .{th}) catch {
            var rollback = th.handle.?;
            th.handle = null;
            th.callbacks = .{};
            rollback.detach() catch {};
            rollback.deinit();
            return failStatus(.einternal, "failed to spawn terminal pump thread");
        };
    }

    if (out_checkpoint_bytes) |ob| {
        const raw = ck_bytes.?;
        if (raw.len == 0) {
            ffi_gpa.free(raw);
            ob.* = null;
            out_checkpoint_len.?.* = 0;
        } else {
            ob.* = raw.ptr;
            out_checkpoint_len.?.* = raw.len;
        }
        ck_bytes = null;
    }
    if (out_attach_meta_json) |om| {
        om.* = meta_z.?.ptr;
        meta_z = null;
    }
    return .ok;
}

fn requireAttachedAttachmentId(th: *OctoiiTerminal) ?core.TerminalAttachmentId {
    th.op_mutex.lockUncancelable(th.core.io());
    defer th.op_mutex.unlock(th.core.io());
    const h = &(th.handle orelse return null);
    return h.attachment_id;
}

pub export fn octoii_terminal_send_bytes(
    terminal: ?*OctoiiTerminal,
    bytes: ?[*]const u8,
    len: usize,
    expected_prompt_id_or_null: ?[*:0]const u8,
) OctoiiStatus {
    clearLastError();
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");
    if (len > protocol.MAX_WIRE_FRAME_BYTES) return failStatus(.invalid_argument, "bytes exceed 4 MiB");
    if (len > 0 and bytes == null) return failStatus(.invalid_argument, "bytes is null");

    const att_id = requireAttachedAttachmentId(th) orelse return failStatus(.invalid_argument, "terminal is not attached");
    const slice = if (len > 0) bytes.?[0..len] else &[_]u8{};
    th.core.client.terminalSendBytes(att_id, slice, cSpanOpt(expected_prompt_id_or_null)) catch |err| {
        return mapError(th.core.client, err, false);
    };
    return .ok;
}

pub export fn octoii_terminal_claim_size(
    terminal: ?*OctoiiTerminal,
    take: u8,
    cols: u16,
    rows: u16,
    out_snapshot_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_snapshot_json) |os| os.* = null else return failStatus(.invalid_argument, "out_snapshot_json is null");
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");

    const sz: core.PtySize = .{ .cols = cols, .rows = rows };
    if (!sz.isValid()) return failStatus(.invalid_argument, "pty size out of bounds");

    const att_id = requireAttachedAttachmentId(th) orelse return failStatus(.invalid_argument, "terminal is not attached");
    const mode: core.SizeClaimMode = if (take != 0) .take else .request;
    const snap = th.core.client.terminalClaimSize(att_id, mode, sz) catch |err| {
        return mapError(th.core.client, err, false);
    };

    const s = stringifyToC(writeJsonSizeOwner, snap) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_snapshot_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_terminal_release_size(
    terminal: ?*OctoiiTerminal,
    out_snapshot_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_snapshot_json) |os| os.* = null else return failStatus(.invalid_argument, "out_snapshot_json is null");
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");

    const att_id = requireAttachedAttachmentId(th) orelse return failStatus(.invalid_argument, "terminal is not attached");
    const snap = th.core.client.terminalReleaseSize(att_id) catch |err| {
        return mapError(th.core.client, err, false);
    };

    const s = stringifyToC(writeJsonSizeOwner, snap) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_snapshot_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_terminal_fetch_history(
    terminal: ?*OctoiiTerminal,
    offset_from_bottom: u64,
    page_lines: u32,
    out_bytes: ?*?[*]u8,
    out_bytes_len: ?*usize,
    out_meta_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_bytes) |ob| ob.* = null;
    if (out_bytes_len) |ol| ol.* = 0;
    if (out_meta_json) |om| om.* = null;
    if (out_bytes != null and out_bytes_len == null) {
        return failStatus(.invalid_argument, "out_bytes_len is null");
    }
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");

    const att_id = requireAttachedAttachmentId(th) orelse return failStatus(.invalid_argument, "terminal is not attached");
    var res = th.core.client.terminalFetchHistory(att_id, offset_from_bottom, page_lines) catch |err| {
        return mapError(th.core.client, err, false);
    };
    defer res.deinit();

    var text_bytes: ?[]u8 = null;
    defer if (text_bytes) |b| ffi_gpa.free(b);
    if (out_bytes != null) {
        text_bytes = res.value.decodeText(ffi_gpa) catch |err| return mapError(null, err, false);
    }

    var meta_z: ?[:0]u8 = null;
    defer if (meta_z) |mz| ffi_gpa.free(mz);
    if (out_meta_json != null) {
        meta_z = stringifyToC(writeJsonHistoryMeta, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    }

    if (out_bytes) |ob| {
        const raw = text_bytes.?;
        if (raw.len == 0) {
            ffi_gpa.free(raw);
            ob.* = null;
            out_bytes_len.?.* = 0;
        } else {
            ob.* = raw.ptr;
            out_bytes_len.?.* = raw.len;
        }
        text_bytes = null;
    }
    if (out_meta_json) |om| {
        om.* = meta_z.?.ptr;
        meta_z = null;
    }
    return .ok;
}

pub export fn octoii_terminal_read_json(
    terminal: ?*OctoiiTerminal,
    include_history_tail: u8,
    history_lines: u32,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");

    var res = th.core.client.procRead(
        th.proc_inst,
        include_history_tail != 0,
        history_lines,
    ) catch |err| return mapError(th.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(writeJsonProcRead, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_terminal_grep_json(
    terminal: ?*OctoiiTerminal,
    pattern: ?[*:0]const u8,
    is_regex: u8,
    case_insensitive: u8,
    context_lines: u32,
    max_matches: u32,
    out_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_json) |oj| oj.* = null else return failStatus(.invalid_argument, "out_json is null");
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");

    const pat = cSpanNonEmpty(pattern) catch return failStatus(.invalid_argument, "pattern is empty or null");
    const ctx_clamped: u8 = @intCast(@min(context_lines, std.math.maxInt(u8)));
    const max_clamped: u16 = if (max_matches == 0)
        core.GrepQuery.default_max_matches
    else
        @intCast(@min(max_matches, std.math.maxInt(u16)));

    var res = th.core.client.procGrep(th.proc_inst, .{
        .pattern = pat,
        .regex = is_regex != 0,
        .case_insensitive = case_insensitive != 0,
        .context_before = ctx_clamped,
        .context_after = ctx_clamped,
        .max_matches = max_clamped,
    }) catch |err| return mapError(th.core.client, err, false);
    defer res.deinit();

    const s = stringifyToC(writeJsonGrepReply, res.value) catch return failStatus(.out_of_memory, "OutOfMemory");
    out_json.?.* = s.ptr;
    return .ok;
}

pub export fn octoii_terminal_pause(terminal: ?*OctoiiTerminal) OctoiiStatus {
    clearLastError();
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");
    th.core.client.procPause(th.proc_inst, true) catch |err| return mapError(th.core.client, err, false);
    return .ok;
}

pub export fn octoii_terminal_resume(terminal: ?*OctoiiTerminal) OctoiiStatus {
    clearLastError();
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");
    th.core.client.procResume(th.proc_inst, true) catch |err| return mapError(th.core.client, err, false);
    return .ok;
}

pub export fn octoii_terminal_stop(
    terminal: ?*OctoiiTerminal,
    signal_or_null: ?[*:0]const u8,
    cascade: u8,
) OctoiiStatus {
    clearLastError();
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");

    const sig: core.StopSignal = if (cSpanOpt(signal_or_null)) |s| blk: {
        if (s.len == 0) break :blk .terminate;
        if (core.StopSignal.fromStr(s)) |parsed| break :blk parsed;
        if (std.ascii.eqlIgnoreCase(s, "int") or std.ascii.eqlIgnoreCase(s, "sigint")) break :blk .interrupt;
        if (std.ascii.eqlIgnoreCase(s, "term") or std.ascii.eqlIgnoreCase(s, "sigterm")) break :blk .terminate;
        if (std.ascii.eqlIgnoreCase(s, "sigkill")) break :blk .kill;
        return failStatus(.invalid_argument, "invalid stop signal");
    } else .terminate;

    th.core.client.procStop(th.proc_inst, sig, cascade != 0) catch |err| return mapError(th.core.client, err, false);
    return .ok;
}

fn detachAndJoinTerminal(th: *OctoiiTerminal, send_rpc: bool) OctoiiStatus {
    var maybe_thread: ?std.Thread = null;

    {
        th.op_mutex.lockUncancelable(th.core.io());
        defer th.op_mutex.unlock(th.core.io());
        while (th.detaching) {
            th.op_cond.waitUncancelable(th.core.io(), &th.op_mutex);
        }
        if (th.handle == null) return .ok;
        th.detaching = true;
        maybe_thread = th.pump_thread;
        th.pump_thread = null;
    }

    var rpc_status: OctoiiStatus = .ok;
    if (send_rpc) {
        th.handle.?.detach() catch |err| {
            rpc_status = mapError(th.core.client, err, false);
        };
    }

    if (maybe_thread) |t| t.join();

    th.op_mutex.lockUncancelable(th.core.io());
    if (th.handle) |*h| {
        h.deinit();
        th.handle = null;
    }
    th.detaching = false;
    th.callbacks = .{};
    th.op_cond.broadcast(th.core.io());
    th.op_mutex.unlock(th.core.io());

    return rpc_status;
}

pub export fn octoii_terminal_detach(terminal: ?*OctoiiTerminal) OctoiiStatus {
    clearLastError();
    const th = terminal orelse return failStatus(.invalid_argument, "terminal is null");
    return detachAndJoinTerminal(th, true);
}

pub export fn octoii_terminal_free(terminal: ?*OctoiiTerminal) void {
    const th = terminal orelse return;
    _ = detachAndJoinTerminal(th, true);
    th.core.release();
    ffi_gpa.destroy(th);
}

// -------------------------------------------------------------------------
// Exported C ABI: 5. OctoiiEventStream
// -------------------------------------------------------------------------

pub export fn octoii_event_stream_next_json(
    stream_handle: ?*OctoiiEventStream,
    timeout_ms: u64,
    out_has_event: ?*u8,
    out_event_json: ?*?[*:0]u8,
) OctoiiStatus {
    clearLastError();
    if (out_has_event) |oh| oh.* = 0;
    if (out_event_json) |oe| oe.* = null;
    if (out_has_event == null or out_event_json == null) {
        return failStatus(.invalid_argument, "output pointer is null");
    }
    const es = stream_handle orelse return failStatus(.invalid_argument, "stream is null");
    const h = &(es.handle orelse return .ok);

    const eff_timeout: ?u64 = if (timeout_ms == std.math.maxInt(u64)) null else timeout_ms;
    var ev_opt = h.nextEvent(eff_timeout) catch |err| return mapError(es.core.client, err, false);
    if (ev_opt) |*ev| {
        defer ev.deinit();
        const s = stringifyToC(writeJsonKernelEvent, ev.event) catch return failStatus(.out_of_memory, "OutOfMemory");
        out_has_event.?.* = 1;
        out_event_json.?.* = s.ptr;
    } else {
        out_has_event.?.* = 0;
        out_event_json.?.* = null;
    }
    return .ok;
}

pub export fn octoii_event_stream_unwatch(stream_handle: ?*OctoiiEventStream) OctoiiStatus {
    clearLastError();
    const es = stream_handle orelse return failStatus(.invalid_argument, "stream is null");
    if (es.handle) |*h| {
        h.unwatch() catch |err| return mapError(es.core.client, err, false);
    }
    return .ok;
}

pub export fn octoii_event_stream_free(stream_handle: ?*OctoiiEventStream) void {
    const es = stream_handle orelse return;
    if (es.handle) |*h| {
        h.deinit();
        es.handle = null;
    }
    es.core.release();
    ffi_gpa.destroy(es);
}

// -------------------------------------------------------------------------
// E2E C ABI Tests
// -------------------------------------------------------------------------

test "C ABI E2E: UDS full lifecycle, 120Hz terminal callbacks, and reverse-order free" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    try std.testing.expectEqual(@as(u32, 1), octoii_abi_version());
    try std.testing.expectEqualStrings("0.1.0", std.mem.span(octoii_version()));

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);
    try tmp.dir.writeFile(io, .{ .sub_path = "work/hello.txt", .data = "ffi-fs-read-payload" });

    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    const work_abs_z = try gpa.allocSentinel(u8, work_abs.len, 0);
    defer gpa.free(work_abs_z);
    @memcpy(work_abs_z, work_abs);

    var rand_b: [8]u8 = undefined;
    io.random(&rand_b);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ffi-{s}.sock", .{std.fmt.bytesToHex(rand_b, .lower)});
    defer gpa.free(sock_path);
    const sock_z = try gpa.allocSentinel(u8, sock_path.len, 0);
    defer gpa.free(sock_z);
    @memcpy(sock_z, sock_path);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "ffi-uds-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    var cl: ?*OctoiiClient = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_connect_unix(sock_z.ptr, "swift-test", &cl));
    try std.testing.expect(cl != null);

    var rtt_ms: u64 = 9999;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_ping(cl, 2_000, &rtt_ms));

    var node: ?*OctoiiNode = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_open_node(cl, &node));

    var node_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_node_info_json(node, &node_json));
    defer octoii_string_free(node_json);
    try std.testing.expect(std.mem.indexOf(u8, std.mem.span(node_json.?), "ffi-uds-node") != null);

    var metrics_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_node_metrics_json(node, &metrics_json));
    defer octoii_string_free(metrics_json);

    var sync_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_node_sync_status_json(node, null, &sync_json));
    defer octoii_string_free(sync_json);

    var asks_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_node_list_asks_json(node, null, 0, &asks_json));
    defer octoii_string_free(asks_json);
    try std.testing.expectEqualStrings("[]", std.mem.span(asks_json.?));

    var ev_stream: ?*OctoiiEventStream = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_watch_events(cl, 0, null, &ev_stream));

    var session: ?*OctoiiSession = null;
    var sess_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_client_create_session(cl, "ffi-sess", work_abs_z.ptr, null, &session, &sess_json),
    );
    defer octoii_string_free(sess_json);
    const SessMeta = struct { session_id: []const u8, rev: u64 };
    var parsed_sess = try std.json.parseFromSlice(SessMeta, gpa, std.mem.span(sess_json.?), .{ .ignore_unknown_fields = true });
    defer parsed_sess.deinit();

    var sess_list_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_list_sessions_json(cl, 0, 0, &sess_list_json));
    defer octoii_string_free(sess_list_json);
    try std.testing.expect(std.mem.indexOf(u8, std.mem.span(sess_list_json.?), "ffi-sess") != null);

    var got_sess_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_session_get_json(session, &got_sess_json));
    defer octoii_string_free(got_sess_json);

    // Test CAS update metadata: succeed at rev 1 -> stale expected_rev=1 returns OCTOII_EREV_CONFLICT + last_error
    const meta_bytes = "{\"tab\":1}";
    var upd_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_session_update_metadata_json(session, parsed_sess.value.rev, "ffi-sess-v2", meta_bytes.ptr, meta_bytes.len, &upd_json),
    );
    defer octoii_string_free(upd_json);
    try std.testing.expect(std.mem.indexOf(u8, std.mem.span(upd_json.?), "ffi-sess-v2") != null);

    var stale_json: ?[*:0]u8 = @ptrFromInt(0x10);
    try std.testing.expectEqual(
        OctoiiStatus.erev_conflict,
        octoii_session_update_metadata_json(session, parsed_sess.value.rev, "stale", null, 0, &stale_json),
    );
    try std.testing.expectEqual(@as(?[*:0]u8, null), stale_json);
    var cas_err: ?[*:0]u8 = null;
    var cas_err_len: usize = 0;
    octoii_last_error(&cas_err, &cas_err_len);
    try std.testing.expect(cas_err != null and cas_err_len > 0);
    octoii_string_free(cas_err);

    // Test octoii_session_fs_read
    var fs_bytes: ?[*]u8 = null;
    var fs_len: usize = 0;
    var fs_meta: ?[*:0]u8 = null;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_session_fs_read(session, "hello.txt", 0, 1024, &fs_bytes, &fs_len, &fs_meta),
    );
    defer octoii_bytes_free(fs_bytes, fs_len);
    defer octoii_string_free(fs_meta);
    try std.testing.expectEqualStrings("ffi-fs-read-payload", fs_bytes.?[0..fs_len]);

    // Test octoii_session_artifact_put + get
    var art_put_json: ?[*:0]u8 = null;
    const art_payload = "binary-artifact-data";
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_session_artifact_put(session, "application/octet-stream", "blob.bin", art_payload.ptr, art_payload.len, &art_put_json),
    );
    defer octoii_string_free(art_put_json);
    const ArtMeta = struct { hash: []const u8 };
    var parsed_art = try std.json.parseFromSlice(ArtMeta, gpa, std.mem.span(art_put_json.?), .{ .ignore_unknown_fields = true });
    defer parsed_art.deinit();
    const hash_z = try gpa.allocSentinel(u8, parsed_art.value.hash.len, 0);
    defer gpa.free(hash_z);
    @memcpy(hash_z, parsed_art.value.hash);

    var art_bytes: ?[*]u8 = null;
    var art_len: usize = 0;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_session_artifact_get(session, hash_z.ptr, &art_bytes, &art_len, null),
    );
    defer octoii_bytes_free(art_bytes, art_len);
    try std.testing.expectEqualStrings(art_payload, art_bytes.?[0..art_len]);

    // Spawn real PTY proc & attach callbacks
    var spawn_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_session_spawn_proc_json(
            session,
            "/bin/sh",
            "[\"-c\",\"echo ffi_ready; read line; echo got:$line; read hold\"]",
            "pty",
            80,
            24,
            &spawn_json,
        ),
    );
    defer octoii_string_free(spawn_json);
    const SpawnMeta = struct { proc_id: []const u8, instance_gen: u64 };
    var parsed_proc = try std.json.parseFromSlice(SpawnMeta, gpa, std.mem.span(spawn_json.?), .{ .ignore_unknown_fields = true });
    defer parsed_proc.deinit();
    const proc_id_z = try gpa.allocSentinel(u8, parsed_proc.value.proc_id.len, 0);
    defer gpa.free(proc_id_z);
    @memcpy(proc_id_z, parsed_proc.value.proc_id);

    var term: ?*OctoiiTerminal = null;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_client_open_terminal(cl, proc_id_z.ptr, parsed_proc.value.instance_gen, &term),
    );

    const CallbackState = struct {
        io: std.Io,
        mutex: std.Io.Mutex = .init,
        buf: std.ArrayList(u8) = .empty,
        size_events: usize = 0,
        exited: bool = false,

        fn onOutput(ctx: ?*anyopaque, bytes: [*]const u8, len: usize, _: u64) callconv(.c) void {
            const self: *@This() = @ptrCast(@alignCast(ctx.?));
            self.mutex.lockUncancelable(self.io);
            defer self.mutex.unlock(self.io);
            self.buf.appendSlice(ffi_gpa, bytes[0..len]) catch {};
        }

        fn onSizeOwner(ctx: ?*anyopaque, _: [*]const u8, _: usize) callconv(.c) void {
            const self: *@This() = @ptrCast(@alignCast(ctx.?));
            self.mutex.lockUncancelable(self.io);
            defer self.mutex.unlock(self.io);
            self.size_events += 1;
        }

        fn onExit(ctx: ?*anyopaque, _: u8, _: i32, _: [*]const u8, _: usize) callconv(.c) void {
            const self: *@This() = @ptrCast(@alignCast(ctx.?));
            self.mutex.lockUncancelable(self.io);
            defer self.mutex.unlock(self.io);
            self.exited = true;
        }
    };

    var cb_state: CallbackState = .{ .io = io };
    defer cb_state.buf.deinit(ffi_gpa);

    const cbs: OctoiiTerminalCallbacks = .{
        .ctx = &cb_state,
        .on_output = CallbackState.onOutput,
        .on_size_owner = CallbackState.onSizeOwner,
        .on_exit = CallbackState.onExit,
    };

    var ck_bytes: ?[*]u8 = null;
    var ck_len: usize = 0;
    var attach_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_terminal_attach(term, 1, 100, 30, &cbs, &ck_bytes, &ck_len, &attach_json),
    );
    defer octoii_bytes_free(ck_bytes, ck_len);
    defer octoii_string_free(attach_json);

    // Send input and wait briefly for echoed marker via C callback
    const msg = "zigffi\n";
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_terminal_send_bytes(term, msg.ptr, msg.len, null));

    var saw_got = false;
    for (0..60) |_| {
        cb_state.mutex.lockUncancelable(io);
        const found = std.mem.indexOf(u8, cb_state.buf.items, "got:zigffi") != null;
        cb_state.mutex.unlock(io);
        if (found) {
            saw_got = true;
            break;
        }
        io.sleep(.{ .nanoseconds = 25 * std.time.ns_per_ms }, .awake) catch {};
    }
    try std.testing.expect(saw_got);

    // Claim & release size + read & grep + fetch history
    var snap_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_terminal_claim_size(term, 1, 120, 40, &snap_json));
    octoii_string_free(snap_json);

    var rel_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_terminal_release_size(term, &rel_json));
    octoii_string_free(rel_json);

    var read_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_terminal_read_json(term, 1, 20, &read_json));
    defer octoii_string_free(read_json);

    var grep_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_terminal_grep_json(term, "got:zigffi", 0, 0, 1, 10, &grep_json));
    defer octoii_string_free(grep_json);
    try std.testing.expect(std.mem.indexOf(u8, std.mem.span(grep_json.?), "got:zigffi") != null);

    var hist_bytes: ?[*]u8 = null;
    var hist_len: usize = 0;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_terminal_fetch_history(term, 0, 50, &hist_bytes, &hist_len, null));
    octoii_bytes_free(hist_bytes, hist_len);

    // Read at least one kernel event from EventStream
    var has_ev: u8 = 0;
    var ev_json: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_event_stream_next_json(ev_stream, 2_000, &has_ev, &ev_json));
    defer octoii_string_free(ev_json);
    try std.testing.expectEqual(@as(u8, 1), has_ev);
    try std.testing.expect(ev_json != null);

    // Cleanly stop PTY proc and verify `on_exit` callback triggers
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_terminal_stop(term, "terminate", 1));
    var saw_exit = false;
    for (0..60) |_| {
        cb_state.mutex.lockUncancelable(io);
        const ex = cb_state.exited;
        cb_state.mutex.unlock(io);
        if (ex) {
            saw_exit = true;
            break;
        }
        io.sleep(.{ .nanoseconds = 25 * std.time.ns_per_ms }, .awake) catch {};
    }
    try std.testing.expect(saw_exit);

    // Reverse-order teardown: free OctoiiClient FIRST while child handles & pump thread live!
    octoii_client_free(cl);

    // Remaining handles keep ClientCore refcounted safely with zero UAF
    var post_info: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_node_info_json(node, &post_info));
    octoii_string_free(post_info);

    octoii_terminal_free(term);
    octoii_event_stream_free(ev_stream);
    octoii_session_free(session);
    octoii_node_free(node);
}

test "C ABI E2E: QUIC transport connect with SignedGrant chain and live octoii_node_revoke_grant" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    var rand_b: [8]u8 = undefined;
    io.random(&rand_b);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ffi-qadm-{s}.sock", .{std.fmt.bytesToHex(rand_b, .lower)});
    defer gpa.free(sock_path);
    const sock_z = try gpa.allocSentinel(u8, sock_path.len, 0);
    defer gpa.free(sock_z);
    @memcpy(sock_z, sock_path);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "ffi-quic-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .enable_quic = true,
        .enable_ice = false,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    const server_addr = (try srv.quicAddrJson(gpa)).?;
    defer gpa.free(server_addr);
    const addr_z = try gpa.allocSentinel(u8, server_addr.len, 0);
    defer gpa.free(addr_z);
    @memcpy(addr_z, server_addr);

    // Derive deterministic PeerId from seed so grant leaf matches Tunnel key
    var client_seed: [32]u8 = @splat(0x5c);
    var seed_tun = try @import("../tunnel/tunnel.zig").Tunnel.bind(.{
        .secret_seed = &client_seed,
        .enable_ice = false,
    });
    const peer_id = try seed_tun.peerId();
    seed_tun.deinit();

    const grant_id = core.GrantId.fromBytes(@splat(0x8b));
    const gid_hex = grant_id.toHex();
    const gid_z = try gpa.allocSentinel(u8, gid_hex.len, 0);
    defer gpa.free(gid_z);
    @memcpy(gid_z, &gid_hex);

    var signed_g = try core.SignedGrant.sign(gpa, .{
        .id = grant_id,
        .parent_grant_id = null,
        .issuer = owner_actor,
        .subject = core.ActorId.fromBytes(peer_id),
        .caps = core.Caps.READ,
        .scope = .{ .allowed_nodes = &.{node_id} },
        .budget = .{},
        .issued_ms = 0,
        .expires_ms = null,
    }, owner_kp);
    defer signed_g.deinit(gpa);

    const grant_chain_cbor = try protocol.wire.ProtocolCodec.encodeAlloc(gpa, @as([]const core.SignedGrant, (&signed_g)[0..1]));
    defer gpa.free(grant_chain_cbor);

    var quic_cl: ?*OctoiiClient = null;
    try std.testing.expectEqual(
        OctoiiStatus.ok,
        octoii_client_connect_quic(
            &client_seed,
            addr_z.ptr,
            grant_chain_cbor.ptr,
            grant_chain_cbor.len,
            "ffi-quic-client",
            0,
            &quic_cl,
        ),
    );
    defer octoii_client_free(quic_cl);

    var qnode: ?*OctoiiNode = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_open_node(quic_cl, &qnode));
    defer octoii_node_free(qnode);

    var qinfo: ?[*:0]u8 = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_node_info_json(qnode, &qinfo));
    defer octoii_string_free(qinfo);
    try std.testing.expect(std.mem.indexOf(u8, std.mem.span(qinfo.?), "ffi-quic-node") != null);

    var qev: ?*OctoiiEventStream = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_watch_events(quic_cl, 0, null, &qev));
    defer octoii_event_stream_free(qev);

    // Owner connects locally over UDS and revokes QUIC grant live via C ABI
    var adm_cl: ?*OctoiiClient = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_connect_unix(sock_z.ptr, "uds-admin", &adm_cl));
    defer octoii_client_free(adm_cl);
    var adm_node: ?*OctoiiNode = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_open_node(adm_cl, &adm_node));
    defer octoii_node_free(adm_node);

    try std.testing.expectEqual(OctoiiStatus.ok, octoii_node_revoke_grant(adm_node, gid_z.ptr, "ffi-revoke"));

    // QUIC event stream hits clean EOF (OCTOII_OK + has_event == 0) and subsequent RPC reports OCTOII_CLOSED
    var has_ev: u8 = 0;
    var ev_json: ?[*:0]u8 = null;
    while (true) {
        const st = octoii_event_stream_next_json(qev, 2_000, &has_ev, &ev_json);
        if (ev_json != null) {
            octoii_string_free(ev_json);
            ev_json = null;
        }
        try std.testing.expectEqual(OctoiiStatus.ok, st);
        if (has_ev == 0) break;
    }

    var after_revoke: ?[*:0]u8 = @ptrFromInt(0x10);
    try std.testing.expectEqual(OctoiiStatus.closed, octoii_node_info_json(qnode, &after_revoke));
    try std.testing.expectEqual(@as(?[*:0]u8, null), after_revoke);
}

test "C ABI Defensive: null checks, invalid arguments, status mappings, and tls_last_error" {
    clearLastError();
    var err_ptr: ?[*:0]u8 = @ptrFromInt(0x10);
    var err_len: usize = 777;
    octoii_last_error(&err_ptr, &err_len);
    try std.testing.expectEqual(@as(?[*:0]u8, null), err_ptr);
    try std.testing.expectEqual(@as(usize, 0), err_len);

    // Null & free safety
    octoii_bytes_free(null, 0);
    octoii_string_free(null);
    octoii_client_close(null);
    octoii_client_free(null);
    octoii_node_free(null);
    octoii_session_free(null);
    octoii_terminal_free(null);
    octoii_event_stream_free(null);

    // Invalid connect arguments populate tls_last_error and zero out_client
    var bad_cl: ?*OctoiiClient = @ptrFromInt(0x20);
    try std.testing.expectEqual(OctoiiStatus.invalid_argument, octoii_client_connect_unix(null, null, &bad_cl));
    try std.testing.expectEqual(@as(?*OctoiiClient, null), bad_cl);

    octoii_last_error(&err_ptr, &err_len);
    try std.testing.expect(err_ptr != null);
    try std.testing.expect(err_len > 0);
    octoii_string_free(err_ptr);

    const seed: [32]u8 = @splat(0x01);
    const bad_cbor = [_]u8{ 0xff, 0xff };
    try std.testing.expectEqual(
        OctoiiStatus.protocol_error,
        octoii_client_connect_quic(&seed, "{}", &bad_cbor, bad_cbor.len, null, 0, &bad_cl),
    );
    try std.testing.expectEqual(@as(?*OctoiiClient, null), bad_cl);

    // Failed connect cleans up ClientCore without leaking and records error
    try std.testing.expectEqual(
        OctoiiStatus.connect_failed,
        octoii_client_connect_unix("/tmp/octoii-definitely-nonexistent-99999.sock", null, &bad_cl),
    );
    try std.testing.expectEqual(@as(?*OctoiiClient, null), bad_cl);
    octoii_last_error(&err_ptr, &err_len);
    try std.testing.expect(err_ptr != null and err_len > 0);
    octoii_string_free(err_ptr);

    // Live daemon status code mapping tests (ENOENT / EREV_CONFLICT / INVALID_ARGUMENT)
    const gpa = std.testing.allocator;
    const io = std.testing.io;
    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);
    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    const work_z = try gpa.allocSentinel(u8, work_abs.len, 0);
    defer gpa.free(work_z);
    @memcpy(work_z, work_abs);

    var rand_b: [8]u8 = undefined;
    io.random(&rand_b);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ffi-def-{s}.sock", .{std.fmt.bytesToHex(rand_b, .lower)});
    defer gpa.free(sock_path);
    const sock_z = try gpa.allocSentinel(u8, sock_path.len, 0);
    defer gpa.free(sock_z);
    @memcpy(sock_z, sock_path);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);
    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "ffi-def-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    var cl: ?*OctoiiClient = null;
    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_connect_unix(sock_z.ptr, null, &cl));
    defer octoii_client_free(cl);

    var sh: ?*OctoiiSession = null;
    try std.testing.expectEqual(
        OctoiiStatus.invalid_argument,
        octoii_client_open_session(cl, "not-hex", &sh),
    );
    try std.testing.expectEqual(
        OctoiiStatus.enoent,
        octoii_client_open_session(cl, "deadbeefdeadbeefdeadbeefdeadbeef", &sh),
    );

    try std.testing.expectEqual(OctoiiStatus.ok, octoii_client_create_session(cl, "def", work_z.ptr, null, &sh, null));
    defer octoii_session_free(sh);

    var out_upd: ?[*:0]u8 = @ptrFromInt(0x10);
    try std.testing.expectEqual(
        OctoiiStatus.erev_conflict,
        octoii_session_update_status_json(sh, "archived", 999, 1, &out_upd),
    );
    try std.testing.expectEqual(@as(?[*:0]u8, null), out_upd);

    var bad_spawn: ?[*:0]u8 = null;
    try std.testing.expectEqual(
        OctoiiStatus.invalid_argument,
        octoii_session_spawn_proc_json(sh, "/bin/sh", null, "bogus-io", 0, 0, &bad_spawn),
    );
}
