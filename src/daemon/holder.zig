//! Octoii `terminal-holder`: frozen v1 ABI self-bootstrapping PTY keeper (RFC-0002 §1.3 / §4.1).
//!
//! Security & durability guarantees:
//! - Minimal frozen binary wire protocol (zero JSON/CBOR/Ghostty/Vault dependencies)
//! - PTY lifetime decoupled from daemon connections: daemon EOF/crash never kills child PTY
//! - Bounded O(1) `ByteRing` circular buffer preserves unacknowledged output across restarts
//! - Seamless hot handoff on `attach(from_seq)`: safely disconnects stale daemon FD & replays backlog
//! - `0600` UDS + peer UID check (`verifyPeerSameUid`) + 256-bit constant-time `hello` token gate
//! - Bootstrap credentials passed strictly via `0600` temp spec file, never via argv (deleted immediately)

const builtin = @import("builtin");
const std = @import("std");
const core = @import("../core/root.zig");
const sandbox = @import("../sandbox/root.zig");
const uds = @import("uds.zig");

pub const HOLDER_ENTRY = "__terminal_holder";
pub const HOLDER_ABI_VERSION: u8 = 1;
pub const HOLDER_MAGIC = [2]u8{ 'O', 'H' };

pub const FRAME_HEADER_BYTES: usize = 8;
/// Exact serialized byte width of the 13 little-endian fields in `HolderState`:
/// holder_gen(8) + terminal_id(16) + pid(4) + pgid(4) + cols(2) + rows(2) +
/// echo_enabled(1) + exited(1) + has_code(1) + exit_code(4) + exit_signal(4) +
/// oldest_seq(8) + latest_seq(8) = 63 bytes.
pub const STATE_PAYLOAD_BYTES: usize = 63;
comptime {
    std.debug.assert(STATE_PAYLOAD_BYTES == 8 + 16 + 4 + 4 + 2 + 2 + 1 + 1 + 1 + 4 + 4 + 8 + 8);
}
pub const OUTPUT_SUBHEADER_BYTES: usize = 9;
pub const EXITED_PAYLOAD_BYTES: usize = 9;
pub const ACK_PAYLOAD_BYTES: usize = 2;

pub const AUTH_TOKEN_BYTES: usize = 32;
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 1024 * 1024;
pub const MAX_OUTPUT_CHUNK_BYTES: usize = MAX_FRAME_PAYLOAD_BYTES - OUTPUT_SUBHEADER_BYTES;
pub const DEFAULT_RING_CAPACITY_BYTES: usize = 256 * 1024;
pub const MAX_RING_CAPACITY_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_BOOTSTRAP_SPEC_BYTES: usize = 1024 * 1024;
pub const MAX_BOOTSTRAP_ITEMS: usize = 4096;

const MAX_CLIENT_CONNS: usize = 16;
const MAX_CLIENT_TX_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIENT_PENDING_EVENTS: usize = 2048;
const HELLO_DEADLINE_MS: u64 = 5_000;
const BOOTSTRAP_MAGIC = [4]u8{ 'O', 'H', 'S', '1' };

const TIOCSCTTY_CMD: c_ulong = if (builtin.os.tag == .linux) 0x540E else 0x20007461;
const TIOCSWINSZ_CMD: c_ulong = if (builtin.os.tag == .linux) 0x5414 else 0x80087467;

const c_pty = struct {
    extern "c" fn openpty(
        amaster: *std.posix.fd_t,
        aslave: *std.posix.fd_t,
        name: ?[*:0]u8,
        termp: ?*const anyopaque,
        winp: ?*const std.posix.winsize,
    ) c_int;
    extern "c" fn ioctl(fd: std.posix.fd_t, request: c_ulong, ...) c_int;
};

pub const Opcode = enum(u8) {
    // Daemon -> Holder
    hello = 0x01,
    attach = 0x02,
    write = 0x03,
    resize = 0x04,
    signal = 0x05,
    query_state = 0x06,
    shutdown = 0x07,

    // Holder -> Daemon
    hello_ack = 0x81,
    output = 0x82,
    exited = 0x83,
    ack = 0x84,

    pub fn fromByte(raw: u8) ?Opcode {
        return switch (raw) {
            0x01 => .hello,
            0x02 => .attach,
            0x03 => .write,
            0x04 => .resize,
            0x05 => .signal,
            0x06 => .query_state,
            0x07 => .shutdown,
            0x81 => .hello_ack,
            0x82 => .output,
            0x83 => .exited,
            0x84 => .ack,
            else => null,
        };
    }
};

pub const SignalCode = enum(u8) {
    sigint = 1,
    sigterm = 2,
    sigkill = 3,
    sigstop = 4,
    sigcont = 5,

    pub fn fromByte(raw: u8) ?SignalCode {
        return switch (raw) {
            1 => .sigint,
            2 => .sigterm,
            3 => .sigkill,
            4 => .sigstop,
            5 => .sigcont,
            else => null,
        };
    }

    pub fn toPosix(self: SignalCode) std.posix.SIG {
        return switch (self) {
            .sigint => .INT,
            .sigterm => .TERM,
            .sigkill => .KILL,
            .sigstop => .STOP,
            .sigcont => .CONT,
        };
    }
};

pub const FrameHeader = struct {
    op: Opcode,
    payload_len: u32,
};

pub const HolderState = struct {
    holder_gen: u64,
    terminal_id: [16]u8,
    pid: i32,
    pgid: i32,
    cols: u16,
    rows: u16,
    echo_enabled: bool,
    exited: bool,
    has_code: bool,
    exit_code: i32,
    exit_signal: i32,
    oldest_seq: u64,
    latest_seq: u64,
};

pub const CodecError = error{
    Truncated,
    BadMagic,
    UnsupportedVersion,
    UnknownOpcode,
    PayloadTooLarge,
    InvalidStatePayload,
    InvalidOutputPayload,
    InvalidExitedPayload,
    InvalidAckPayload,
};

pub fn encodeFrameHeader(op: Opcode, payload_len: u32) error{PayloadTooLarge}![FRAME_HEADER_BYTES]u8 {
    if (payload_len > MAX_FRAME_PAYLOAD_BYTES) return error.PayloadTooLarge;
    var out: [FRAME_HEADER_BYTES]u8 = undefined;
    out[0] = HOLDER_MAGIC[0];
    out[1] = HOLDER_MAGIC[1];
    out[2] = HOLDER_ABI_VERSION;
    out[3] = @backingInt(op);
    std.mem.writeInt(u32, out[4..8], payload_len, .little);
    return out;
}

pub fn decodeFrameHeader(raw: []const u8) CodecError!FrameHeader {
    if (raw.len < FRAME_HEADER_BYTES) return error.Truncated;
    if (raw[0] != HOLDER_MAGIC[0] or raw[1] != HOLDER_MAGIC[1]) return error.BadMagic;
    if (raw[2] != HOLDER_ABI_VERSION) return error.UnsupportedVersion;
    const op = Opcode.fromByte(raw[3]) orelse return error.UnknownOpcode;
    const payload_len = std.mem.readInt(u32, raw[4..8], .little);
    if (payload_len > MAX_FRAME_PAYLOAD_BYTES) return error.PayloadTooLarge;
    return .{
        .op = op,
        .payload_len = payload_len,
    };
}

pub fn encodeStatePayload(st: HolderState) [STATE_PAYLOAD_BYTES]u8 {
    var out: [STATE_PAYLOAD_BYTES]u8 = undefined;
    std.mem.writeInt(u64, out[0..8], st.holder_gen, .little);
    @memcpy(out[8..24], &st.terminal_id);
    std.mem.writeInt(i32, out[24..28], st.pid, .little);
    std.mem.writeInt(i32, out[28..32], st.pgid, .little);
    std.mem.writeInt(u16, out[32..34], st.cols, .little);
    std.mem.writeInt(u16, out[34..36], st.rows, .little);
    out[36] = if (st.echo_enabled) 1 else 0;
    out[37] = if (st.exited) 1 else 0;
    out[38] = if (st.has_code) 1 else 0;
    std.mem.writeInt(i32, out[39..43], st.exit_code, .little);
    std.mem.writeInt(i32, out[43..47], st.exit_signal, .little);
    std.mem.writeInt(u64, out[47..55], st.oldest_seq, .little);
    std.mem.writeInt(u64, out[55..63], st.latest_seq, .little);
    return out;
}

pub fn decodeStatePayload(raw: []const u8) error{InvalidStatePayload}!HolderState {
    if (raw.len != STATE_PAYLOAD_BYTES) return error.InvalidStatePayload;
    if (raw[36] > 1 or raw[37] > 1 or raw[38] > 1) return error.InvalidStatePayload;
    const oldest_seq = std.mem.readInt(u64, raw[47..55], .little);
    const latest_seq = std.mem.readInt(u64, raw[55..63], .little);
    if (oldest_seq > latest_seq) return error.InvalidStatePayload;
    return .{
        .holder_gen = std.mem.readInt(u64, raw[0..8], .little),
        .terminal_id = raw[8..24].*,
        .pid = std.mem.readInt(i32, raw[24..28], .little),
        .pgid = std.mem.readInt(i32, raw[28..32], .little),
        .cols = std.mem.readInt(u16, raw[32..34], .little),
        .rows = std.mem.readInt(u16, raw[34..36], .little),
        .echo_enabled = raw[36] == 1,
        .exited = raw[37] == 1,
        .has_code = raw[38] == 1,
        .exit_code = std.mem.readInt(i32, raw[39..43], .little),
        .exit_signal = std.mem.readInt(i32, raw[43..47], .little),
        .oldest_seq = oldest_seq,
        .latest_seq = latest_seq,
    };
}

pub const OutputChunk = struct {
    start_seq: u64,
    echo_enabled: bool,
    data: []u8,

    pub fn deinit(self: *OutputChunk, gpa: std.mem.Allocator) void {
        gpa.free(self.data);
        self.* = undefined;
    }
};

pub const ExitStatus = struct {
    has_code: bool,
    exit_code: i32,
    exit_signal: i32,
};

pub const HolderEvent = union(enum) {
    output: OutputChunk,
    exited: ExitStatus,

    pub fn deinit(self: *HolderEvent, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .output => |*o| o.deinit(gpa),
            .exited => {},
        }
        self.* = undefined;
    }
};

/// O(1) bounded circular byte buffer keyed by global monotonic byte offset (`seq`).
pub const ByteRing = struct {
    buf: []u8,
    head: usize = 0,
    len: usize = 0,
    base_seq: u64 = 0,
    end_seq: u64 = 0,

    pub const ReadSlice = struct {
        start_seq: u64,
        bytes: []u8,

        pub fn deinit(self: *ReadSlice, gpa: std.mem.Allocator) void {
            gpa.free(self.bytes);
            self.* = undefined;
        }
    };

    pub fn init(gpa: std.mem.Allocator, capacity: usize) !ByteRing {
        if (capacity == 0 or capacity > MAX_RING_CAPACITY_BYTES) {
            return error.InvalidCapacity;
        }
        return .{
            .buf = try gpa.alloc(u8, capacity),
        };
    }

    pub fn deinit(self: *ByteRing, gpa: std.mem.Allocator) void {
        gpa.free(self.buf);
        self.* = undefined;
    }

    pub fn push(self: *ByteRing, data: []const u8) void {
        if (data.len == 0) return;
        const cap = self.buf.len;

        if (data.len >= cap) {
            const tail = data[data.len - cap ..];
            @memcpy(self.buf[0..cap], tail);
            self.head = 0;
            self.len = cap;
            self.end_seq +|= data.len;
            self.base_seq = self.end_seq - cap;
            return;
        }

        const avail = cap - self.len;
        if (data.len > avail) {
            const drop = data.len - avail;
            self.head = (self.head + drop) % cap;
            self.len -= drop;
            self.base_seq += drop;
        }

        const write_pos = (self.head + self.len) % cap;
        const first = @min(data.len, cap - write_pos);
        @memcpy(self.buf[write_pos .. write_pos + first], data[0..first]);
        if (first < data.len) {
            const rem = data.len - first;
            @memcpy(self.buf[0..rem], data[first..]);
        }

        self.len += data.len;
        self.end_seq +|= data.len;
    }

    pub fn readFromAlloc(self: *const ByteRing, gpa: std.mem.Allocator, from_seq: u64) !ReadSlice {
        const start_seq = @max(from_seq, self.base_seq);
        if (start_seq >= self.end_seq) {
            return .{
                .start_seq = self.end_seq,
                .bytes = try gpa.alloc(u8, 0),
            };
        }

        const skip: usize = @intCast(start_seq - self.base_seq);
        const count: usize = @intCast(self.end_seq - start_seq);
        const out = try gpa.alloc(u8, count);
        errdefer gpa.free(out);

        const cap = self.buf.len;
        const read_pos = (self.head + skip) % cap;
        const first = @min(count, cap - read_pos);
        @memcpy(out[0..first], self.buf[read_pos .. read_pos + first]);
        if (first < count) {
            const rem = count - first;
            @memcpy(out[first..], self.buf[0..rem]);
        }

        return .{
            .start_seq = start_seq,
            .bytes = out,
        };
    }
};

pub const HolderSpawnOptions = struct {
    socket_path: []const u8,
    auth_token: [AUTH_TOKEN_BYTES]u8,
    holder_gen: u64,
    terminal_id: [16]u8,
    program: []const u8,
    args: []const []const u8 = &.{},
    cwd: ?[]const u8 = null,
    pty_size: core.PtySize = .{ .cols = 80, .rows = 24 },
    env: []const sandbox.EnvPair = &.{},
    ring_capacity: usize = DEFAULT_RING_CAPACITY_BYTES,
};

pub fn verifyPeerSameUid(fd: std.posix.fd_t) bool {
    return uds.verifyPeerUid(fd, std.c.geteuid());
}

/// Owned bootstrap specification decoded from a `0600` spec file.
/// Scrubs `auth_token` in place on `deinit()`.
pub const DecodedBootstrapSpec = struct {
    arena: std.heap.ArenaAllocator,
    opts: HolderSpawnOptions,

    pub fn deinit(self: *DecodedBootstrapSpec) void {
        std.crypto.secureZero(u8, &self.opts.auth_token);
        self.arena.deinit();
        self.* = undefined;
    }

    pub fn asSpawnOptions(self: *const DecodedBootstrapSpec) HolderSpawnOptions {
        return self.opts;
    }
};

pub const BootstrapSpec = struct {
    pub fn encodeAlloc(gpa: std.mem.Allocator, opts: HolderSpawnOptions) ![]u8 {
        if (opts.socket_path.len == 0 or opts.socket_path.len > uds.MAX_SUN_PATH_BYTES or hasNul(opts.socket_path)) {
            return error.InvalidBootstrapSpec;
        }
        if (opts.program.len == 0 or hasNul(opts.program)) return error.InvalidBootstrapSpec;
        if (opts.cwd) |c| if (c.len == 0 or hasNul(c)) return error.InvalidBootstrapSpec;
        if (!opts.pty_size.isValid()) return error.InvalidBootstrapSpec;
        if (opts.ring_capacity == 0 or opts.ring_capacity > MAX_RING_CAPACITY_BYTES) return error.InvalidBootstrapSpec;
        if (opts.args.len > MAX_BOOTSTRAP_ITEMS or opts.env.len > MAX_BOOTSTRAP_ITEMS) return error.InvalidBootstrapSpec;

        var buf: std.ArrayList(u8) = .empty;
        errdefer {
            std.crypto.secureZero(u8, buf.items);
            buf.deinit(gpa);
        }

        try buf.appendSlice(gpa, &BOOTSTRAP_MAGIC);
        try buf.appendSlice(gpa, &opts.auth_token);
        try appendInt(gpa, &buf, u64, opts.holder_gen);
        try buf.appendSlice(gpa, &opts.terminal_id);
        try appendInt(gpa, &buf, u16, opts.pty_size.cols);
        try appendInt(gpa, &buf, u16, opts.pty_size.rows);
        try appendInt(gpa, &buf, u64, opts.ring_capacity);

        try appendStr(gpa, &buf, opts.socket_path);
        try appendStr(gpa, &buf, opts.program);
        if (opts.cwd) |cwd| {
            try buf.append(gpa, 1);
            try appendStr(gpa, &buf, cwd);
        } else {
            try buf.append(gpa, 0);
        }

        try appendInt(gpa, &buf, u32, @intCast(opts.args.len));
        for (opts.args) |arg| {
            if (hasNul(arg)) return error.InvalidBootstrapSpec;
            try appendStr(gpa, &buf, arg);
        }

        try appendInt(gpa, &buf, u32, @intCast(opts.env.len));
        for (opts.env) |pair| {
            if (hasNul(pair.key) or hasNul(pair.value)) return error.InvalidBootstrapSpec;
            try appendStr(gpa, &buf, pair.key);
            try appendStr(gpa, &buf, pair.value);
        }

        if (buf.items.len > MAX_BOOTSTRAP_SPEC_BYTES) return error.InvalidBootstrapSpec;
        return try buf.toOwnedSlice(gpa);
    }

    pub fn decodeAlloc(gpa: std.mem.Allocator, raw: []const u8) !DecodedBootstrapSpec {
        if (raw.len > MAX_BOOTSTRAP_SPEC_BYTES or raw.len < 4 + AUTH_TOKEN_BYTES + 8 + 16 + 2 + 2 + 8) {
            return error.InvalidBootstrapSpec;
        }
        if (!std.mem.eql(u8, raw[0..4], &BOOTSTRAP_MAGIC)) return error.InvalidBootstrapSpec;

        var arena_state = std.heap.ArenaAllocator.init(gpa);
        errdefer arena_state.deinit();
        const aa = arena_state.allocator();

        var off: usize = 4;
        var auth_token: [AUTH_TOKEN_BYTES]u8 = raw[off..][0..AUTH_TOKEN_BYTES].*;
        errdefer std.crypto.secureZero(u8, &auth_token);
        off += AUTH_TOKEN_BYTES;

        const holder_gen = try readIntAt(raw, &off, u64);
        if (off + 16 > raw.len) return error.InvalidBootstrapSpec;
        const terminal_id: [16]u8 = raw[off..][0..16].*;
        off += 16;

        const cols = try readIntAt(raw, &off, u16);
        const rows = try readIntAt(raw, &off, u16);
        const pty_size: core.PtySize = .{ .cols = cols, .rows = rows };
        if (!pty_size.isValid()) return error.InvalidBootstrapSpec;

        const ring_cap_u64 = try readIntAt(raw, &off, u64);
        if (ring_cap_u64 == 0 or ring_cap_u64 > MAX_RING_CAPACITY_BYTES) return error.InvalidBootstrapSpec;
        const ring_capacity: usize = @intCast(ring_cap_u64);

        const socket_path = try readDupStr(aa, raw, &off);
        if (socket_path.len == 0 or socket_path.len > uds.MAX_SUN_PATH_BYTES or hasNul(socket_path)) {
            return error.InvalidBootstrapSpec;
        }
        const program = try readDupStr(aa, raw, &off);
        if (program.len == 0 or hasNul(program)) return error.InvalidBootstrapSpec;

        if (off >= raw.len) return error.InvalidBootstrapSpec;
        const has_cwd = raw[off];
        off += 1;
        var cwd: ?[]const u8 = null;
        if (has_cwd == 1) {
            const c = try readDupStr(aa, raw, &off);
            if (c.len == 0 or hasNul(c)) return error.InvalidBootstrapSpec;
            cwd = c;
        } else if (has_cwd != 0) {
            return error.InvalidBootstrapSpec;
        }

        const args_count = try readIntAt(raw, &off, u32);
        if (args_count > MAX_BOOTSTRAP_ITEMS) return error.InvalidBootstrapSpec;
        const args = try aa.alloc([]const u8, args_count);
        for (args) |*slot| {
            const s = try readDupStr(aa, raw, &off);
            if (hasNul(s)) return error.InvalidBootstrapSpec;
            slot.* = s;
        }

        const env_count = try readIntAt(raw, &off, u32);
        if (env_count > MAX_BOOTSTRAP_ITEMS) return error.InvalidBootstrapSpec;
        const env = try aa.alloc(sandbox.EnvPair, env_count);
        for (env) |*pair| {
            const k = try readDupStr(aa, raw, &off);
            const v = try readDupStr(aa, raw, &off);
            if (hasNul(k) or hasNul(v)) return error.InvalidBootstrapSpec;
            pair.* = .{ .key = k, .value = v };
        }

        if (off != raw.len) return error.InvalidBootstrapSpec;

        return .{
            .arena = arena_state,
            .opts = .{
                .socket_path = socket_path,
                .auth_token = auth_token,
                .holder_gen = holder_gen,
                .terminal_id = terminal_id,
                .program = program,
                .args = args,
                .cwd = cwd,
                .pty_size = pty_size,
                .env = env,
                .ring_capacity = ring_capacity,
            },
        };
    }

    fn appendInt(gpa: std.mem.Allocator, buf: *std.ArrayList(u8), comptime T: type, val: T) !void {
        var bytes: [@sizeOf(T)]u8 = undefined;
        std.mem.writeInt(T, &bytes, val, .little);
        try buf.appendSlice(gpa, &bytes);
    }

    fn appendStr(gpa: std.mem.Allocator, buf: *std.ArrayList(u8), s: []const u8) !void {
        if (buf.items.len + 4 + s.len > MAX_BOOTSTRAP_SPEC_BYTES) return error.InvalidBootstrapSpec;
        try appendInt(gpa, buf, u32, @intCast(s.len));
        try buf.appendSlice(gpa, s);
    }

    fn readIntAt(raw: []const u8, off: *usize, comptime T: type) error{InvalidBootstrapSpec}!T {
        const size = @sizeOf(T);
        if (off.* + size > raw.len) return error.InvalidBootstrapSpec;
        const val = std.mem.readInt(T, raw[off.*..][0..size], .little);
        off.* += size;
        return val;
    }

    fn readDupStr(aa: std.mem.Allocator, raw: []const u8, off: *usize) ![]u8 {
        const len = try readIntAt(raw, off, u32);
        if (len > raw.len - off.*) return error.InvalidBootstrapSpec;
        const slice = try aa.dupe(u8, raw[off.* .. off.* + len]);
        off.* += len;
        return slice;
    }
};

pub const HolderServer = struct {
    const ConnPhase = enum {
        awaiting_hello,
        authenticated,
    };

    const ClientConn = struct {
        fd: std.posix.fd_t,
        phase: ConnPhase = .awaiting_hello,
        is_attached: bool = false,
        dead: bool = false,
        hello_deadline_ms: u64,
        rx_buf: std.ArrayList(u8) = .empty,
        tx_queue: std.ArrayList(u8) = .empty,
        tx_offset: usize = 0,

        fn deinit(self: *ClientConn, gpa: std.mem.Allocator) void {
            _ = std.posix.system.close(self.fd);
            self.rx_buf.deinit(gpa);
            self.tx_queue.deinit(gpa);
            gpa.destroy(self);
        }
    };

    io: std.Io,
    gpa: std.mem.Allocator,
    socket_path: []u8,
    socket_path_z: [:0]u8,
    auth_token: [AUTH_TOKEN_BYTES]u8,
    listen_fd: std.posix.fd_t,
    master_fd: std.posix.fd_t,
    wake_pipe: [2]std.posix.fd_t,
    ring: ByteRing,
    state: HolderState,
    reaped: bool = false,
    master_eof: bool = false,
    shutdown_requested: bool = false,
    shutdown_kill_child: bool = false,
    socket_unlinked: bool = false,
    stop_requested: std.atomic.Value(bool) = .init(false),
    thread: ?std.Thread = null,
    conns: std.ArrayList(*ClientConn) = .empty,

    /// Starts a background holder event-loop thread.
    /// `deinit()` stops the thread, kills & reaps any active child, unlinks socket, and frees all memory.
    pub fn startThread(io: std.Io, gpa: std.mem.Allocator, opts: HolderSpawnOptions) !*HolderServer {
        const self = try initCore(io, gpa, opts);
        errdefer self.destroyCore(true);

        self.thread = try std.Thread.spawn(.{}, serverThreadMain, .{self});
        return self;
    }

    /// Runs the holder server synchronously in the current OS process until a `shutdown` command arrives.
    pub fn runBlocking(io: std.Io, gpa: std.mem.Allocator, opts: HolderSpawnOptions) !u8 {
        const self = try initCore(io, gpa, opts);
        defer self.destroyCore(false);

        self.runEventLoop();
        return 0;
    }

    pub fn deinit(self: *HolderServer) void {
        self.stop_requested.store(true, .release);
        var b = [_]u8{1};
        _ = std.c.write(self.wake_pipe[1], &b, 1);

        if (self.thread) |t| {
            t.join();
            self.thread = null;
        }

        self.destroyCore(true);
    }

    fn serverThreadMain(self: *HolderServer) void {
        self.runEventLoop();
    }

    fn initCore(io: std.Io, gpa: std.mem.Allocator, opts: HolderSpawnOptions) !*HolderServer {
        if (opts.socket_path.len == 0 or opts.socket_path.len > uds.MAX_SUN_PATH_BYTES or hasNul(opts.socket_path)) {
            return error.InvalidSocketPath;
        }
        if (opts.program.len == 0 or hasNul(opts.program)) return error.InvalidProgram;
        if (!opts.pty_size.isValid()) return error.InvalidPtySize;

        var ring = try ByteRing.init(gpa, opts.ring_capacity);
        errdefer ring.deinit(gpa);

        const socket_path_dup = try gpa.dupe(u8, opts.socket_path);
        errdefer gpa.free(socket_path_dup);
        const socket_path_z = try gpa.dupeSentinel(u8, opts.socket_path, 0);
        errdefer gpa.free(socket_path_z);

        const listen_fd = try bindSocket0600(io, socket_path_dup, socket_path_z);
        errdefer {
            _ = std.posix.system.close(listen_fd);
            _ = std.c.unlink(socket_path_z.ptr);
        }

        var wake_pipe: [2]std.posix.fd_t = undefined;
        if (std.c.pipe(&wake_pipe) != 0) return error.PipeFailed;
        errdefer {
            _ = std.posix.system.close(wake_pipe[0]);
            _ = std.posix.system.close(wake_pipe[1]);
        }
        setCloexec(wake_pipe[0]);
        setCloexec(wake_pipe[1]);
        setNonblocking(wake_pipe[0]);
        setNonblocking(wake_pipe[1]);

        const spawned = try spawnPtyChild(io, gpa, opts);
        errdefer {
            killAndReapChild(spawned.pid, spawned.pid);
            _ = std.posix.system.close(spawned.master_fd);
        }

        const self = try gpa.create(HolderServer);
        self.* = .{
            .io = io,
            .gpa = gpa,
            .socket_path = socket_path_dup,
            .socket_path_z = socket_path_z,
            .auth_token = opts.auth_token,
            .listen_fd = listen_fd,
            .master_fd = spawned.master_fd,
            .wake_pipe = wake_pipe,
            .ring = ring,
            .state = .{
                .holder_gen = opts.holder_gen,
                .terminal_id = opts.terminal_id,
                .pid = spawned.pid,
                .pgid = spawned.pid,
                .cols = opts.pty_size.cols,
                .rows = opts.pty_size.rows,
                .echo_enabled = probeEchoEnabled(spawned.master_fd),
                .exited = false,
                .has_code = false,
                .exit_code = 0,
                .exit_signal = 0,
                .oldest_seq = 0,
                .latest_seq = 0,
            },
        };
        return self;
    }

    fn destroyCore(self: *HolderServer, force_kill_child: bool) void {
        if ((force_kill_child or self.shutdown_kill_child) and !self.reaped and self.state.pid > 0) {
            killAndReapChild(self.state.pid, self.state.pgid);
            self.reaped = true;
            self.state.exited = true;
        }

        for (self.conns.items) |conn| conn.deinit(self.gpa);
        self.conns.deinit(self.gpa);

        _ = std.posix.system.close(self.master_fd);
        _ = std.posix.system.close(self.listen_fd);
        _ = std.posix.system.close(self.wake_pipe[0]);
        _ = std.posix.system.close(self.wake_pipe[1]);

        self.unlinkSocketOnce();

        std.crypto.secureZero(u8, &self.auth_token);
        self.ring.deinit(self.gpa);
        self.gpa.free(self.socket_path_z);
        self.gpa.free(self.socket_path);
        self.gpa.destroy(self);
    }

    fn unlinkSocketOnce(self: *HolderServer) void {
        if (!self.socket_unlinked) {
            _ = std.c.unlink(self.socket_path_z.ptr);
            self.socket_unlinked = true;
        }
    }

    fn runEventLoop(self: *HolderServer) void {
        while (!self.stop_requested.load(.acquire) and !self.shutdown_requested) {
            _ = self.reapChildWnohang(true);

            var pfds: [3 + MAX_CLIENT_CONNS]std.posix.pollfd = undefined;
            pfds[0] = .{ .fd = self.wake_pipe[0], .events = std.posix.POLL.IN, .revents = 0 };
            pfds[1] = .{ .fd = self.listen_fd, .events = std.posix.POLL.IN, .revents = 0 };
            var nfds: usize = 2;

            var master_idx: ?usize = null;
            if (!self.master_eof) {
                master_idx = nfds;
                pfds[nfds] = .{ .fd = self.master_fd, .events = std.posix.POLL.IN, .revents = 0 };
                nfds += 1;
            }

            const conn_base = nfds;
            const pre_poll_conns = self.conns.items.len;
            var has_pending_hello = false;
            for (self.conns.items) |conn| {
                if (conn.phase == .awaiting_hello) has_pending_hello = true;
                var events: @TypeOf(@as(std.posix.pollfd, undefined).events) = std.posix.POLL.IN;
                if (conn.tx_offset < conn.tx_queue.items.len) {
                    events |= std.posix.POLL.OUT;
                }
                pfds[nfds] = .{ .fd = conn.fd, .events = events, .revents = 0 };
                nfds += 1;
            }

            const timeout_ms: i32 = if (!self.state.exited) 15 else if (has_pending_hello) 50 else 250;
            const rc = std.posix.poll(pfds[0..nfds], timeout_ms) catch |err| switch (err) {
                else => continue,
            };

            if ((pfds[0].revents & std.posix.POLL.IN) != 0) {
                var drain: [64]u8 = undefined;
                _ = std.c.read(self.wake_pipe[0], &drain, drain.len);
                if (self.stop_requested.load(.acquire)) break;
            }

            if (rc > 0) {
                if (master_idx) |idx| {
                    const rev = pfds[idx].revents;
                    if ((rev & (std.posix.POLL.IN | std.posix.POLL.HUP | std.posix.POLL.ERR | std.posix.POLL.NVAL)) != 0) {
                        self.drainMasterFd(true, true);
                    }
                }

                const now_ms = nowAwakeMs(self.io);
                for (0..pre_poll_conns) |i| {
                    const conn = self.conns.items[i];
                    if (conn.dead) continue;
                    const rev = pfds[conn_base + i].revents;

                    if (conn.phase == .awaiting_hello and now_ms >= conn.hello_deadline_ms) {
                        conn.dead = true;
                        continue;
                    }

                    if ((rev & std.posix.POLL.OUT) != 0) {
                        self.flushConnTx(conn);
                    }
                    if (!conn.dead and (rev & (std.posix.POLL.IN | std.posix.POLL.HUP)) != 0) {
                        self.readConnRx(conn);
                    }
                    if (!conn.dead and (rev & (std.posix.POLL.ERR | std.posix.POLL.NVAL)) != 0 and (rev & std.posix.POLL.IN) == 0) {
                        conn.dead = true;
                    }
                }

                if ((pfds[1].revents & std.posix.POLL.IN) != 0) {
                    self.acceptPendingClients();
                }
            } else if (has_pending_hello) {
                const now_ms = nowAwakeMs(self.io);
                for (self.conns.items) |conn| {
                    if (conn.phase == .awaiting_hello and now_ms >= conn.hello_deadline_ms) {
                        conn.dead = true;
                    }
                }
            }

            if (self.shutdown_requested) {
                self.flushAllActiveTx(200);
                self.unlinkSocketOnce();
                break;
            }

            self.reapDeadConns();
        }
    }

    fn drainMasterFd(self: *HolderServer, notify_attached: bool, allow_reap: bool) void {
        var total_read: usize = 0;
        var buf: [4096]u8 = undefined;
        while (total_read < 64 * 1024) {
            const n = std.c.read(self.master_fd, &buf, buf.len);
            if (n > 0) {
                const chunk_len: usize = @intCast(n);
                const start_seq = self.ring.end_seq;
                self.ring.push(buf[0..chunk_len]);
                self.state.oldest_seq = self.ring.base_seq;
                self.state.latest_seq = self.ring.end_seq;
                self.state.echo_enabled = probeEchoEnabled(self.master_fd);

                if (notify_attached) {
                    if (self.findAttachedConn()) |attached| {
                        self.enqueueOutputFrame(attached, start_seq, self.state.echo_enabled, buf[0..chunk_len]) catch {
                            attached.dead = true;
                            attached.is_attached = false;
                        };
                    }
                }
                total_read += chunk_len;
                continue;
            }
            if (n == 0) {
                self.master_eof = true;
                break;
            }
            const err = std.posix.errno(n);
            switch (err) {
                .INTR => continue,
                .AGAIN => break,
                else => {
                    self.master_eof = true;
                    break;
                },
            }
        }
        if (allow_reap and self.master_eof) {
            _ = self.reapChildWnohang(notify_attached);
        }
    }

    fn reapChildWnohang(self: *HolderServer, notify_attached: bool) bool {
        if (self.reaped) return true;
        var status: c_int = 0;
        const rc = std.c.waitpid(self.state.pid, &status, @intCast(std.c.W.NOHANG));
        if (rc != self.state.pid) return false;

        // Drain any remaining PTY bytes BEFORE reporting `.exited`.
        if (!self.master_eof) {
            self.drainMasterFd(notify_attached, false);
        }

        const ustat: u32 = @bitCast(status);
        var has_code = false;
        var exit_code: i32 = 0;
        var exit_signal: i32 = 0;
        if (std.c.W.IFEXITED(ustat)) {
            has_code = true;
            exit_code = @intCast(std.c.W.EXITSTATUS(ustat));
        } else if (std.c.W.IFSIGNALED(ustat)) {
            exit_signal = @intCast(@backingInt(std.c.W.TERMSIG(ustat)));
        }

        self.reaped = true;
        self.state.exited = true;
        self.state.has_code = has_code;
        self.state.exit_code = exit_code;
        self.state.exit_signal = exit_signal;

        if (notify_attached) {
            if (self.findAttachedConn()) |attached| {
                self.enqueueExitedFrame(attached, has_code, exit_code, exit_signal) catch {
                    attached.dead = true;
                    attached.is_attached = false;
                };
            }
        }
        return true;
    }

    fn acceptPendingClients(self: *HolderServer) void {
        while (true) {
            const rc = std.c.accept(self.listen_fd, null, null);
            if (rc < 0) {
                const err = std.posix.errno(rc);
                if (err == .INTR) continue;
                break;
            }
            const cfd: std.posix.fd_t = @intCast(rc);
            setCloexec(cfd);
            setNonblocking(cfd);
            setNoSigpipe(cfd);

            if (!verifyPeerSameUid(cfd)) {
                _ = std.posix.system.close(cfd);
                continue;
            }

            if (self.conns.items.len >= MAX_CLIENT_CONNS) {
                self.evictOldestPending();
                if (self.conns.items.len >= MAX_CLIENT_CONNS) {
                    _ = std.posix.system.close(cfd);
                    continue;
                }
            }

            const conn = self.gpa.create(ClientConn) catch {
                _ = std.posix.system.close(cfd);
                continue;
            };
            conn.* = .{
                .fd = cfd,
                .hello_deadline_ms = nowAwakeMs(self.io) + HELLO_DEADLINE_MS,
            };
            self.conns.append(self.gpa, conn) catch {
                _ = std.posix.system.close(cfd);
                self.gpa.destroy(conn);
                continue;
            };
        }
    }

    fn evictOldestPending(self: *HolderServer) void {
        for (self.conns.items, 0..) |conn, idx| {
            if (conn.phase == .awaiting_hello) {
                _ = self.conns.orderedRemove(idx);
                conn.deinit(self.gpa);
                return;
            }
        }
    }

    fn findAttachedConn(self: *HolderServer) ?*ClientConn {
        for (self.conns.items) |conn| {
            if (!conn.dead and conn.is_attached) return conn;
        }
        return null;
    }

    fn reapDeadConns(self: *HolderServer) void {
        var i: usize = self.conns.items.len;
        while (i > 0) {
            i -= 1;
            const conn = self.conns.items[i];
            if (conn.dead) {
                _ = self.conns.swapRemove(i);
                conn.deinit(self.gpa);
            }
        }
    }

    fn readConnRx(self: *HolderServer, conn: *ClientConn) void {
        var tmp: [4096]u8 = undefined;
        while (true) {
            const n = std.c.read(conn.fd, &tmp, tmp.len);
            if (n > 0) {
                const got: usize = @intCast(n);
                if (conn.rx_buf.items.len + got > FRAME_HEADER_BYTES + MAX_FRAME_PAYLOAD_BYTES + 64) {
                    conn.dead = true;
                    return;
                }
                conn.rx_buf.appendSlice(self.gpa, tmp[0..got]) catch {
                    conn.dead = true;
                    return;
                };
                self.processConnFrames(conn);
                if (conn.dead or self.shutdown_requested) return;
                continue;
            }
            if (n == 0) {
                // Client disconnected: mark conn dead, NEVER kill PTY child!
                conn.dead = true;
                conn.is_attached = false;
                return;
            }
            const err = std.posix.errno(n);
            switch (err) {
                .INTR => continue,
                .AGAIN => return,
                else => {
                    conn.dead = true;
                    conn.is_attached = false;
                    return;
                },
            }
        }
    }

    fn processConnFrames(self: *HolderServer, conn: *ClientConn) void {
        while (!conn.dead and !self.shutdown_requested) {
            if (conn.rx_buf.items.len < FRAME_HEADER_BYTES) break;
            const hdr = decodeFrameHeader(conn.rx_buf.items[0..FRAME_HEADER_BYTES]) catch {
                conn.dead = true;
                return;
            };
            const total_len = FRAME_HEADER_BYTES + @as(usize, hdr.payload_len);
            if (conn.rx_buf.items.len < total_len) break;

            const payload = conn.rx_buf.items[FRAME_HEADER_BYTES..total_len];
            self.handleClientFrame(conn, hdr.op, payload) catch {
                conn.dead = true;
                return;
            };

            const rem = conn.rx_buf.items.len - total_len;
            if (rem > 0) {
                std.mem.copyForwards(u8, conn.rx_buf.items[0..rem], conn.rx_buf.items[total_len..]);
            }
            conn.rx_buf.items.len = rem;
        }
    }

    fn handleClientFrame(self: *HolderServer, conn: *ClientConn, op: Opcode, payload: []const u8) !void {
        if (conn.phase == .awaiting_hello) {
            if (op != .hello or payload.len != AUTH_TOKEN_BYTES) {
                conn.dead = true;
                return;
            }
            const candidate: [AUTH_TOKEN_BYTES]u8 = payload[0..AUTH_TOKEN_BYTES].*;
            if (!std.crypto.timing_safe.eql([AUTH_TOKEN_BYTES]u8, candidate, self.auth_token)) {
                conn.dead = true;
                return;
            }
            conn.phase = .authenticated;
            self.refreshStateSnapshot();
            try self.enqueueStateFrame(conn, .hello_ack);
            self.flushConnTx(conn);
            return;
        }

        switch (op) {
            .hello => {
                conn.dead = true;
            },
            .attach => {
                if (payload.len != 8) {
                    try self.enqueueAckFrame(conn, .attach, 1);
                    self.flushConnTx(conn);
                    return;
                }
                const from_seq = std.mem.readInt(u64, payload[0..8], .little);

                // Detach any prior daemon connection cleanly without touching the PTY child.
                for (self.conns.items) |other| {
                    if (other != conn and other.is_attached) {
                        other.is_attached = false;
                        other.dead = true;
                        _ = std.c.shutdown(other.fd, 2);
                    }
                }
                conn.is_attached = true;

                var backlog = try self.ring.readFromAlloc(self.gpa, from_seq);
                defer backlog.deinit(self.gpa);

                if (backlog.bytes.len > 0) {
                    var off: usize = 0;
                    while (off < backlog.bytes.len) {
                        const n = @min(MAX_OUTPUT_CHUNK_BYTES, backlog.bytes.len - off);
                        try self.enqueueOutputFrame(
                            conn,
                            backlog.start_seq + off,
                            self.state.echo_enabled,
                            backlog.bytes[off .. off + n],
                        );
                        off += n;
                    }
                }
                if (self.state.exited) {
                    try self.enqueueExitedFrame(
                        conn,
                        self.state.has_code,
                        self.state.exit_code,
                        self.state.exit_signal,
                    );
                }
                try self.enqueueAckFrame(conn, .attach, 0);
                self.flushConnTx(conn);
            },
            .write => {
                const ok = self.writeToMaster(payload);
                try self.enqueueAckFrame(conn, .write, if (ok) 0 else 1);
                self.flushConnTx(conn);
            },
            .resize => {
                if (payload.len != 4 or self.state.exited) {
                    try self.enqueueAckFrame(conn, .resize, 1);
                    self.flushConnTx(conn);
                    return;
                }
                const cols = std.mem.readInt(u16, payload[0..2], .little);
                const rows = std.mem.readInt(u16, payload[2..4], .little);
                const sz: core.PtySize = .{ .cols = cols, .rows = rows };
                if (!sz.isValid()) {
                    try self.enqueueAckFrame(conn, .resize, 1);
                    self.flushConnTx(conn);
                    return;
                }
                const ws: std.posix.winsize = .{
                    .row = rows,
                    .col = cols,
                    .xpixel = 0,
                    .ypixel = 0,
                };
                if (c_pty.ioctl(self.master_fd, TIOCSWINSZ_CMD, @intFromPtr(&ws)) < 0) {
                    try self.enqueueAckFrame(conn, .resize, 1);
                } else {
                    self.state.cols = cols;
                    self.state.rows = rows;
                    try self.enqueueAckFrame(conn, .resize, 0);
                }
                self.flushConnTx(conn);
            },
            .signal => {
                if (payload.len != 2 or self.state.exited) {
                    try self.enqueueAckFrame(conn, .signal, 1);
                    self.flushConnTx(conn);
                    return;
                }
                const sig = SignalCode.fromByte(payload[0]) orelse {
                    try self.enqueueAckFrame(conn, .signal, 1);
                    self.flushConnTx(conn);
                    return;
                };
                const cascade = payload[1] != 0;
                const target_pid: std.posix.pid_t = if (cascade and self.state.pgid > 0) -self.state.pgid else self.state.pid;
                std.posix.kill(target_pid, sig.toPosix()) catch {
                    if (cascade) {
                        std.posix.kill(self.state.pid, sig.toPosix()) catch {
                            try self.enqueueAckFrame(conn, .signal, 1);
                            self.flushConnTx(conn);
                            return;
                        };
                    } else {
                        try self.enqueueAckFrame(conn, .signal, 1);
                        self.flushConnTx(conn);
                        return;
                    }
                };
                try self.enqueueAckFrame(conn, .signal, 0);
                self.flushConnTx(conn);
            },
            .query_state => {
                if (payload.len != 0) {
                    conn.dead = true;
                    return;
                }
                self.refreshStateSnapshot();
                try self.enqueueStateFrame(conn, .hello_ack);
                self.flushConnTx(conn);
            },
            .shutdown => {
                if (payload.len != 1) {
                    try self.enqueueAckFrame(conn, .shutdown, 1);
                    self.flushConnTx(conn);
                    return;
                }
                const kill_child = payload[0] != 0;
                self.shutdown_kill_child = kill_child;
                if (kill_child and !self.reaped and self.state.pid > 0) {
                    killAndReapChild(self.state.pid, self.state.pgid);
                    self.reaped = true;
                    self.state.exited = true;
                }
                try self.enqueueAckFrame(conn, .shutdown, 0);
                self.shutdown_requested = true;
            },
            .hello_ack, .output, .exited, .ack => {
                conn.dead = true;
            },
        }
    }

    fn refreshStateSnapshot(self: *HolderServer) void {
        self.state.echo_enabled = probeEchoEnabled(self.master_fd);
        self.state.oldest_seq = self.ring.base_seq;
        self.state.latest_seq = self.ring.end_seq;
    }

    fn writeToMaster(self: *HolderServer, bytes: []const u8) bool {
        if (self.state.exited or self.master_eof) return false;
        var off: usize = 0;
        const deadline_ms = nowAwakeMs(self.io) + 500;
        while (off < bytes.len) {
            const n = std.c.write(self.master_fd, bytes[off..].ptr, bytes.len - off);
            if (n > 0) {
                off += @intCast(n);
                continue;
            }
            const err = std.posix.errno(n);
            switch (err) {
                .INTR => continue,
                .AGAIN => {
                    const now = nowAwakeMs(self.io);
                    if (now >= deadline_ms) return false;
                    const rem_i32: i32 = @intCast(@min(@as(u64, 50), deadline_ms - now));
                    var pfd = [_]std.posix.pollfd{.{
                        .fd = self.master_fd,
                        .events = std.posix.POLL.OUT,
                        .revents = 0,
                    }};
                    _ = std.posix.poll(&pfd, rem_i32) catch return false;
                    if (self.reapChildWnohang(true)) return false;
                },
                else => return false,
            }
        }
        return true;
    }

    fn enqueueFrameBytes(conn: *ClientConn, gpa: std.mem.Allocator, op: Opcode, payload: []const u8) !void {
        if (conn.dead) return error.ClientDead;
        if (conn.tx_queue.items.len - conn.tx_offset + FRAME_HEADER_BYTES + payload.len > MAX_CLIENT_TX_QUEUE_BYTES) {
            return error.TxQueueFull;
        }
        const hdr = try encodeFrameHeader(op, @intCast(payload.len));
        try conn.tx_queue.appendSlice(gpa, &hdr);
        if (payload.len > 0) {
            try conn.tx_queue.appendSlice(gpa, payload);
        }
    }

    fn enqueueStateFrame(self: *HolderServer, conn: *ClientConn, op: Opcode) !void {
        const body = encodeStatePayload(self.state);
        try enqueueFrameBytes(conn, self.gpa, op, &body);
    }

    fn enqueueAckFrame(self: *HolderServer, conn: *ClientConn, acked_op: Opcode, status: u8) !void {
        const body = [_]u8{ @backingInt(acked_op), status };
        try enqueueFrameBytes(conn, self.gpa, .ack, &body);
    }

    fn enqueueExitedFrame(
        self: *HolderServer,
        conn: *ClientConn,
        has_code: bool,
        exit_code: i32,
        exit_signal: i32,
    ) !void {
        var body: [EXITED_PAYLOAD_BYTES]u8 = undefined;
        body[0] = if (has_code) 1 else 0;
        std.mem.writeInt(i32, body[1..5], exit_code, .little);
        std.mem.writeInt(i32, body[5..9], exit_signal, .little);
        try enqueueFrameBytes(conn, self.gpa, .exited, &body);
    }

    fn enqueueOutputFrame(
        self: *HolderServer,
        conn: *ClientConn,
        start_seq: u64,
        echo_enabled: bool,
        chunk: []const u8,
    ) !void {
        if (conn.dead) return error.ClientDead;
        var off: usize = 0;
        while (off < chunk.len) {
            const take = @min(MAX_OUTPUT_CHUNK_BYTES, chunk.len - off);
            if (conn.tx_queue.items.len - conn.tx_offset + FRAME_HEADER_BYTES + OUTPUT_SUBHEADER_BYTES + take > MAX_CLIENT_TX_QUEUE_BYTES) {
                return error.TxQueueFull;
            }
            var head_buf: [FRAME_HEADER_BYTES + OUTPUT_SUBHEADER_BYTES]u8 = undefined;
            const hdr = try encodeFrameHeader(.output, @intCast(OUTPUT_SUBHEADER_BYTES + take));
            @memcpy(head_buf[0..FRAME_HEADER_BYTES], &hdr);
            std.mem.writeInt(u64, head_buf[FRAME_HEADER_BYTES..][0..8], start_seq + off, .little);
            head_buf[FRAME_HEADER_BYTES + 8] = if (echo_enabled) 1 else 0;
            try conn.tx_queue.appendSlice(self.gpa, &head_buf);
            try conn.tx_queue.appendSlice(self.gpa, chunk[off .. off + take]);
            off += take;
        }
    }

    fn flushConnTx(self: *HolderServer, conn: *ClientConn) void {
        _ = self;
        while (conn.tx_offset < conn.tx_queue.items.len) {
            const rem = conn.tx_queue.items[conn.tx_offset..];
            const n = sendBytesNoSigpipe(conn.fd, rem);
            if (n > 0) {
                conn.tx_offset += @intCast(n);
                continue;
            }
            const err = std.posix.errno(n);
            switch (err) {
                .INTR => continue,
                .AGAIN => break,
                else => {
                    conn.dead = true;
                    conn.is_attached = false;
                    return;
                },
            }
        }
        if (conn.tx_offset >= conn.tx_queue.items.len) {
            conn.tx_queue.clearRetainingCapacity();
            conn.tx_offset = 0;
        }
    }

    fn flushAllActiveTx(self: *HolderServer, max_wait_ms: u64) void {
        const deadline_ms = nowAwakeMs(self.io) + max_wait_ms;
        while (true) {
            var any_pending = false;
            for (self.conns.items) |conn| {
                if (conn.dead) continue;
                self.flushConnTx(conn);
                if (!conn.dead and conn.tx_offset < conn.tx_queue.items.len) {
                    any_pending = true;
                }
            }
            if (!any_pending) break;
            const now = nowAwakeMs(self.io);
            if (now >= deadline_ms) break;
            var pfd = [_]std.posix.pollfd{.{ .fd = -1, .events = 0, .revents = 0 }};
            for (self.conns.items) |conn| {
                if (!conn.dead and conn.tx_offset < conn.tx_queue.items.len) {
                    pfd[0] = .{ .fd = conn.fd, .events = std.posix.POLL.OUT, .revents = 0 };
                    break;
                }
            }
            if (pfd[0].fd < 0) break;
            _ = std.posix.poll(&pfd, @intCast(@min(@as(u64, 25), deadline_ms - now))) catch break;
        }
    }
};

/// Daemon-side control handle for talking to an active `HolderServer`.
/// `deinit()` ONLY closes the daemon socket — it NEVER terminates the holder or PTY child!
pub const HolderClient = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    fd: std.posix.fd_t,
    current_state: HolderState,
    pending_events: std.ArrayList(HolderEvent) = .empty,
    write_mutex: std.Io.Mutex = .init,
    closed: std.atomic.Value(bool) = .init(false),

    pub fn connect(
        io: std.Io,
        gpa: std.mem.Allocator,
        socket_path: []const u8,
        auth_token: [AUTH_TOKEN_BYTES]u8,
    ) !*HolderClient {
        return connectExpected(io, gpa, socket_path, auth_token, null, null);
    }

    pub fn connectExpected(
        io: std.Io,
        gpa: std.mem.Allocator,
        socket_path: []const u8,
        auth_token: [AUTH_TOKEN_BYTES]u8,
        expected_gen: ?u64,
        expected_terminal_id: ?[16]u8,
    ) !*HolderClient {
        const fd = try connectUdsFd(socket_path);
        errdefer _ = std.posix.system.close(fd);

        if (!verifyPeerSameUid(fd)) return error.PermissionDenied;

        // Send `hello` with 32-byte auth token.
        var hello_buf: [FRAME_HEADER_BYTES + AUTH_TOKEN_BYTES]u8 = undefined;
        const hdr = try encodeFrameHeader(.hello, AUTH_TOKEN_BYTES);
        @memcpy(hello_buf[0..FRAME_HEADER_BYTES], &hdr);
        @memcpy(hello_buf[FRAME_HEADER_BYTES..], &auth_token);
        defer std.crypto.secureZero(u8, &hello_buf);

        try writeAllFd(fd, &hello_buf);

        const raw_ack = readOneFrameAlloc(fd, null, 5_000, gpa) catch |err| switch (err) {
            error.UnexpectedEof => return error.AuthenticationFailed,
            else => return err,
        } orelse return error.AuthenticationFailed;
        defer gpa.free(raw_ack.payload);

        if (raw_ack.op != .hello_ack) return error.UnexpectedResponse;
        const st = try decodeStatePayload(raw_ack.payload);

        if (expected_gen) |g| if (st.holder_gen != g) return error.HolderIdentityMismatch;
        if (expected_terminal_id) |tid| {
            if (!std.mem.eql(u8, &st.terminal_id, &tid)) return error.HolderIdentityMismatch;
        }

        const self = try gpa.create(HolderClient);
        self.* = .{
            .io = io,
            .gpa = gpa,
            .fd = fd,
            .current_state = st,
        };
        return self;
    }

    /// Disconnects this client handle WITHOUT shutting down or signaling the holder/PTY.
    pub fn deinit(self: *HolderClient) void {
        if (!self.closed.swap(true, .acq_rel)) {
            _ = std.c.shutdown(self.fd, 2);
            _ = std.posix.system.close(self.fd);
        }
        for (self.pending_events.items) |*ev| ev.deinit(self.gpa);
        self.pending_events.deinit(self.gpa);
        self.gpa.destroy(self);
    }

    pub fn state(self: *const HolderClient) HolderState {
        return self.current_state;
    }

    pub fn attach(self: *HolderClient, from_seq: u64) !void {
        var payload: [8]u8 = undefined;
        std.mem.writeInt(u64, &payload, from_seq, .little);
        try self.sendFrame(.attach, &payload);
        try self.waitForAck(.attach, 5_000);
    }

    pub fn write(self: *HolderClient, bytes: []const u8) !void {
        if (bytes.len == 0) {
            try self.sendFrame(.write, &.{});
            try self.waitForAck(.write, 5_000);
            return;
        }
        var off: usize = 0;
        while (off < bytes.len) {
            const n = @min(MAX_FRAME_PAYLOAD_BYTES, bytes.len - off);
            try self.sendFrame(.write, bytes[off .. off + n]);
            try self.waitForAck(.write, 5_000);
            off += n;
        }
    }

    pub fn resize(self: *HolderClient, cols: u16, rows: u16) !void {
        var payload: [4]u8 = undefined;
        std.mem.writeInt(u16, payload[0..2], cols, .little);
        std.mem.writeInt(u16, payload[2..4], rows, .little);
        try self.sendFrame(.resize, &payload);
        try self.waitForAck(.resize, 5_000);
    }

    pub fn signal(self: *HolderClient, sig: SignalCode, cascade_pgid: bool) !void {
        const payload = [_]u8{ @backingInt(sig), if (cascade_pgid) 1 else 0 };
        try self.sendFrame(.signal, &payload);
        try self.waitForAck(.signal, 5_000);
    }

    pub fn queryState(self: *HolderClient) !HolderState {
        try self.sendFrame(.query_state, &.{});
        while (true) {
            const raw = (try readOneFrameAlloc(self.fd, &self.closed, 5_000, self.gpa)) orelse return error.UnexpectedEof;
            if (raw.op == .hello_ack) {
                defer self.gpa.free(raw.payload);
                const st = try decodeStatePayload(raw.payload);
                self.current_state = st;
                return st;
            }
            try self.consumeNonTerminalFrame(raw);
        }
    }

    pub fn readNextEvent(self: *HolderClient, timeout_ms: ?i32) !?HolderEvent {
        if (self.pending_events.items.len > 0) {
            return self.pending_events.orderedRemove(0);
        }

        while (true) {
            const raw = (try readOneFrameAlloc(self.fd, &self.closed, timeout_ms, self.gpa)) orelse return null;
            switch (raw.op) {
                .output => return try decodeOwnedOutputFrame(self.gpa, raw.payload),
                .exited => return .{ .exited = try self.decodeAndRecordExit(raw.payload) },
                .hello_ack => {
                    defer self.gpa.free(raw.payload);
                    self.current_state = try decodeStatePayload(raw.payload);
                },
                .ack => self.gpa.free(raw.payload),
                else => {
                    self.gpa.free(raw.payload);
                    return error.UnexpectedResponse;
                },
            }
        }
    }

    pub fn shutdown(self: *HolderClient, kill_child: bool) !void {
        const payload = [_]u8{if (kill_child) 1 else 0};
        try self.sendFrame(.shutdown, &payload);
        self.waitForAck(.shutdown, 5_000) catch |err| switch (err) {
            error.UnexpectedEof => {},
            else => return err,
        };
    }

    fn sendFrame(self: *HolderClient, op: Opcode, payload: []const u8) !void {
        if (self.closed.load(.acquire)) return error.Closed;
        const hdr = try encodeFrameHeader(op, @intCast(payload.len));

        self.write_mutex.lockUncancelable(self.io);
        defer self.write_mutex.unlock(self.io);

        try writeAllFd(self.fd, &hdr);
        if (payload.len > 0) {
            try writeAllFd(self.fd, payload);
        }
    }

    fn waitForAck(self: *HolderClient, expected_op: Opcode, timeout_ms: i32) !void {
        while (true) {
            const raw = (try readOneFrameAlloc(self.fd, &self.closed, timeout_ms, self.gpa)) orelse return error.UnexpectedEof;
            if (raw.op == .ack) {
                defer self.gpa.free(raw.payload);
                if (raw.payload.len != ACK_PAYLOAD_BYTES) return error.InvalidAckPayload;
                const acked = Opcode.fromByte(raw.payload[0]) orelse return error.InvalidAckPayload;
                if (acked != expected_op) return error.UnexpectedResponse;
                if (raw.payload[1] != 0) return error.HolderCommandRejected;
                return;
            }
            try self.consumeNonTerminalFrame(raw);
        }
    }

    fn consumeNonTerminalFrame(self: *HolderClient, raw: RawFrame) !void {
        switch (raw.op) {
            .output, .exited => try self.pushBufferedFrame(raw),
            .hello_ack => {
                defer self.gpa.free(raw.payload);
                self.current_state = try decodeStatePayload(raw.payload);
            },
            .ack => self.gpa.free(raw.payload),
            else => {
                self.gpa.free(raw.payload);
                return error.UnexpectedResponse;
            },
        }
    }

    fn decodeAndRecordExit(self: *HolderClient, payload: []u8) !ExitStatus {
        defer self.gpa.free(payload);
        const ex = try decodeExitedPayload(payload);
        self.current_state.exited = true;
        self.current_state.has_code = ex.has_code;
        self.current_state.exit_code = ex.exit_code;
        self.current_state.exit_signal = ex.exit_signal;
        return ex;
    }

    fn pushBufferedFrame(self: *HolderClient, raw: RawFrame) !void {
        if (self.pending_events.items.len >= MAX_CLIENT_PENDING_EVENTS) {
            self.gpa.free(raw.payload);
            return error.PendingQueueFull;
        }
        switch (raw.op) {
            .output => {
                var ev = try decodeOwnedOutputFrame(self.gpa, raw.payload);
                errdefer ev.deinit(self.gpa);
                try self.pending_events.append(self.gpa, ev);
            },
            .exited => {
                const ex = try self.decodeAndRecordExit(raw.payload);
                try self.pending_events.append(self.gpa, .{ .exited = ex });
            },
            else => self.gpa.free(raw.payload),
        }
    }
};

/// Entry point invoked from `src/main.zig` when `argv[1] == HOLDER_ENTRY` (`__terminal_holder`).
/// Expects `args` = `["--spec", "<path>"]`; deletes the `0600` spec file immediately after reading
/// and zeroes all copies of `auth_token` before entering `HolderServer.runBlocking`.
pub fn runHolderEntry(io: std.Io, gpa: std.mem.Allocator, args: []const []const u8) !u8 {
    if (args.len != 2 or !std.mem.eql(u8, args[0], "--spec") or args[1].len == 0) {
        return error.InvalidHolderArgs;
    }
    const spec_path = args[1];

    const raw_spec = try std.Io.Dir.cwd().readFileAlloc(io, spec_path, gpa, .limited(MAX_BOOTSTRAP_SPEC_BYTES));
    std.Io.Dir.cwd().deleteFile(io, spec_path) catch {};
    defer {
        std.crypto.secureZero(u8, raw_spec);
        gpa.free(raw_spec);
    }

    var decoded = try BootstrapSpec.decodeAlloc(gpa, raw_spec);
    defer decoded.deinit();

    return try HolderServer.runBlocking(io, gpa, decoded.asSpawnOptions());
}

/// Spawns an isolated holder OS process (`fork` + `setsid` + `execve`) using a `0600` bootstrap spec file
/// (so `auth_token` is never exposed in argv) and waits until the holder UDS socket is ready.
pub fn spawnDetachedHolder(
    io: std.Io,
    gpa: std.mem.Allocator,
    exe_path: []const u8,
    opts: HolderSpawnOptions,
) !std.c.pid_t {
    if (exe_path.len == 0 or hasNul(exe_path)) return error.InvalidExecutable;

    var arena_state = std.heap.ArenaAllocator.init(gpa);
    defer arena_state.deinit();
    const aa = arena_state.allocator();

    const exe_z = try aa.dupeSentinel(u8, exe_path, 0);
    const spec_path = try std.fmt.allocPrint(aa, "{s}.spec", .{opts.socket_path});
    const spec_path_z = try aa.dupeSentinel(u8, spec_path, 0);

    const encoded = try BootstrapSpec.encodeAlloc(gpa, opts);
    defer {
        std.crypto.secureZero(u8, encoded);
        gpa.free(encoded);
    }
    try writeFileAtomic0600Abs(io, aa, spec_path, encoded);

    var delete_spec_on_err = true;
    errdefer if (delete_spec_on_err) {
        std.Io.Dir.cwd().deleteFile(io, spec_path) catch {};
    };

    const argv_ptrs = try aa.allocSentinel(?[*:0]const u8, 4, null);
    argv_ptrs[0] = exe_z.ptr;
    argv_ptrs[1] = HOLDER_ENTRY;
    argv_ptrs[2] = "--spec";
    argv_ptrs[3] = spec_path_z.ptr;

    const envp_ptrs = try buildHolderSelfEnvZ(aa, opts.env);

    const fork_rc = std.c.fork();
    if (fork_rc < 0) return error.ForkFailed;
    if (fork_rc == 0) {
        _ = std.c.setsid();
        redirectStdioToDevNull();
        closeExtraFds();
        _ = std.c.execve(exe_z.ptr, argv_ptrs.ptr, envp_ptrs.ptr);
        std.c._exit(127);
    }

    const holder_pid: std.c.pid_t = fork_rc;
    delete_spec_on_err = false;
    errdefer {
        killAndReapChild(holder_pid, holder_pid);
        std.Io.Dir.cwd().deleteFile(io, spec_path) catch {};
        std.Io.Dir.cwd().deleteFile(io, opts.socket_path) catch {};
    }

    try waitForHolderReady(io, holder_pid, opts.socket_path, 5_000);
    return holder_pid;
}

fn waitForHolderReady(
    io: std.Io,
    holder_pid: std.c.pid_t,
    socket_path: []const u8,
    timeout_ms: u64,
) !void {
    const deadline_ms = nowAwakeMs(io) + timeout_ms;
    while (true) {
        var status: c_int = 0;
        if (std.c.waitpid(holder_pid, &status, @intCast(std.c.W.NOHANG)) == holder_pid) {
            return error.HolderExitedEarly;
        }
        if (tryProbeUds(socket_path)) {
            return;
        }
        if (nowAwakeMs(io) >= deadline_ms) {
            return error.HolderStartTimeout;
        }
        std.Io.sleep(io, .{ .nanoseconds = 10 * std.time.ns_per_ms }, .awake) catch {};
    }
}

fn tryProbeUds(socket_path: []const u8) bool {
    const fd = connectUdsFd(socket_path) catch return false;
    const same_uid = verifyPeerSameUid(fd);
    _ = std.posix.system.close(fd);
    return same_uid;
}

// -----------------------------------------------------------------------------
// Wire & POSIX Low-Level Helpers
// -----------------------------------------------------------------------------

const RawFrame = struct {
    op: Opcode,
    payload: []u8,
};

fn decodeOwnedOutputFrame(gpa: std.mem.Allocator, payload: []u8) !HolderEvent {
    defer gpa.free(payload);
    if (payload.len < OUTPUT_SUBHEADER_BYTES) return error.InvalidOutputPayload;
    if (payload[8] > 1) return error.InvalidOutputPayload;

    const start_seq = std.mem.readInt(u64, payload[0..8], .little);
    const echo_enabled = payload[8] == 1;
    const data = try gpa.dupe(u8, payload[OUTPUT_SUBHEADER_BYTES..]);
    return .{ .output = .{
        .start_seq = start_seq,
        .echo_enabled = echo_enabled,
        .data = data,
    } };
}

fn decodeExitedPayload(payload: []const u8) error{InvalidExitedPayload}!ExitStatus {
    if (payload.len != EXITED_PAYLOAD_BYTES) return error.InvalidExitedPayload;
    if (payload[0] > 1) return error.InvalidExitedPayload;
    return .{
        .has_code = payload[0] == 1,
        .exit_code = std.mem.readInt(i32, payload[1..5], .little),
        .exit_signal = std.mem.readInt(i32, payload[5..9], .little),
    };
}

fn readOneFrameAlloc(
    fd: std.posix.fd_t,
    closed_flag: ?*const std.atomic.Value(bool),
    timeout_ms: ?i32,
    gpa: std.mem.Allocator,
) !?RawFrame {
    var hdr_bytes: [FRAME_HEADER_BYTES]u8 = undefined;
    if (!(try readExactFd(fd, closed_flag, timeout_ms, &hdr_bytes))) {
        return null;
    }
    const hdr = try decodeFrameHeader(&hdr_bytes);
    const payload = try gpa.alloc(u8, hdr.payload_len);
    errdefer gpa.free(payload);

    if (hdr.payload_len > 0) {
        if (!(try readExactFd(fd, closed_flag, timeout_ms, payload))) {
            return error.UnexpectedEof;
        }
    }
    return .{
        .op = hdr.op,
        .payload = payload,
    };
}

fn readExactFd(
    fd: std.posix.fd_t,
    closed_flag: ?*const std.atomic.Value(bool),
    timeout_ms: ?i32,
    out: []u8,
) !bool {
    var got: usize = 0;
    while (got < out.len) {
        if (closed_flag) |cf| if (cf.load(.acquire)) return false;

        if (timeout_ms != null) {
            var pfds = [_]std.posix.pollfd{
                .{ .fd = fd, .events = std.posix.POLL.IN, .revents = 0 },
            };
            const rc = std.posix.poll(&pfds, timeout_ms.?) catch return error.IoError;
            if (rc == 0) return error.Timeout;
            if ((pfds[0].revents & (std.posix.POLL.ERR | std.posix.POLL.NVAL)) != 0 and
                (pfds[0].revents & std.posix.POLL.IN) == 0)
            {
                return error.UnexpectedEof;
            }
        }

        const n = std.c.read(fd, out[got..].ptr, out.len - got);
        if (n > 0) {
            got += @intCast(n);
            continue;
        }
        if (n == 0) {
            return if (got == 0) false else error.UnexpectedEof;
        }
        const err = std.posix.errno(n);
        switch (err) {
            .INTR, .AGAIN => continue,
            else => return error.UnexpectedEof,
        }
    }
    return true;
}

fn writeAllFd(fd: std.posix.fd_t, data: []const u8) !void {
    var off: usize = 0;
    while (off < data.len) {
        const n = sendBytesNoSigpipe(fd, data[off..]);
        if (n > 0) {
            off += @intCast(n);
            continue;
        }
        const err = std.posix.errno(n);
        if (err == .INTR or err == .AGAIN) continue;
        return error.IoError;
    }
}

fn sendBytesNoSigpipe(fd: std.posix.fd_t, data: []const u8) isize {
    return if (@hasDecl(std.c, "MSG") and @hasDecl(std.c.MSG, "NOSIGNAL"))
        std.c.send(fd, data.ptr, data.len, std.c.MSG.NOSIGNAL)
    else
        std.c.write(fd, data.ptr, data.len);
}

fn bindSocket0600(io: std.Io, socket_path: []const u8, socket_path_z: [:0]const u8) !std.posix.fd_t {
    if (std.Io.Dir.cwd().statFile(io, socket_path, .{ .follow_symlinks = false })) |st| {
        if (st.kind != .unix_domain_socket) return error.PathExistsNotSocket;
        try std.Io.Dir.cwd().deleteFile(io, socket_path);
    } else |err| switch (err) {
        error.FileNotFound => {},
        else => return error.BindFailed,
    }

    const raw_fd = std.c.socket(std.c.AF.UNIX, std.c.SOCK.STREAM, 0);
    if (raw_fd < 0) return error.BindFailed;
    const listen_fd: std.posix.fd_t = @intCast(raw_fd);
    errdefer _ = std.posix.system.close(listen_fd);

    setCloexec(listen_fd);
    setNonblocking(listen_fd);

    var addr: std.c.sockaddr.un = .{
        .family = std.c.AF.UNIX,
        .path = @splat(0),
    };
    @memcpy(addr.path[0..socket_path.len], socket_path);
    const addr_len: std.c.socklen_t = @intCast(@offsetOf(std.c.sockaddr.un, "path") + socket_path.len + 1);
    if (@hasField(std.c.sockaddr.un, "len")) {
        addr.len = @intCast(addr_len);
    }

    if (std.c.bind(listen_fd, @ptrCast(&addr), addr_len) != 0) {
        return error.BindFailed;
    }
    errdefer _ = std.c.unlink(socket_path_z.ptr);

    if (std.c.chmod(socket_path_z.ptr, 0o600) != 0) {
        return error.BindFailed;
    }
    if (std.c.listen(listen_fd, 64) != 0) {
        return error.BindFailed;
    }
    return listen_fd;
}

fn connectUdsFd(socket_path: []const u8) !std.posix.fd_t {
    if (socket_path.len == 0 or socket_path.len > uds.MAX_SUN_PATH_BYTES or hasNul(socket_path)) {
        return error.PathTooLong;
    }
    const raw_fd = std.c.socket(std.c.AF.UNIX, std.c.SOCK.STREAM, 0);
    if (raw_fd < 0) return error.ConnectFailed;
    const fd: std.posix.fd_t = @intCast(raw_fd);
    errdefer _ = std.posix.system.close(fd);

    setCloexec(fd);
    setNoSigpipe(fd);

    var addr: std.c.sockaddr.un = .{
        .family = std.c.AF.UNIX,
        .path = @splat(0),
    };
    @memcpy(addr.path[0..socket_path.len], socket_path);
    const addr_len: std.c.socklen_t = @intCast(@offsetOf(std.c.sockaddr.un, "path") + socket_path.len + 1);
    if (@hasField(std.c.sockaddr.un, "len")) {
        addr.len = @intCast(addr_len);
    }

    if (std.c.connect(fd, @ptrCast(&addr), addr_len) != 0) {
        return error.ConnectFailed;
    }
    return fd;
}

const SpawnedPty = struct {
    master_fd: std.posix.fd_t,
    pid: std.c.pid_t,
};

fn spawnPtyChild(io: std.Io, gpa: std.mem.Allocator, opts: HolderSpawnOptions) !SpawnedPty {
    var arena_state = std.heap.ArenaAllocator.init(gpa);
    defer arena_state.deinit();
    const aa = arena_state.allocator();

    const exe_z = try resolveExecutableZ(aa, opts.program, opts.env);
    const cwd_z: ?[*:0]const u8 = if (opts.cwd) |cwd| blk: {
        if (cwd.len == 0 or hasNul(cwd)) return error.InvalidCwd;
        break :blk (try aa.dupeSentinel(u8, cwd, 0)).ptr;
    } else null;

    const argv_ptrs = try buildArgvZSentinel(aa, opts.program, opts.args);
    const envp_ptrs = try buildPtyEnvZ(aa, opts.env);

    var ws: std.posix.winsize = .{
        .row = opts.pty_size.rows,
        .col = opts.pty_size.cols,
        .xpixel = 0,
        .ypixel = 0,
    };
    var master_fd: std.posix.fd_t = undefined;
    var slave_fd: std.posix.fd_t = undefined;
    if (c_pty.openpty(&master_fd, &slave_fd, null, null, &ws) < 0) {
        return error.OpenPtyFailed;
    }
    errdefer _ = std.posix.system.close(master_fd);
    setCloexec(master_fd);
    setNonblocking(master_fd);

    if (std.posix.tcgetattr(master_fd)) |attrs_init| {
        var attrs = attrs_init;
        attrs.iflag.IUTF8 = true;
        std.posix.tcsetattr(master_fd, .NOW, attrs) catch {};
    } else |_| {}

    const fork_rc = std.c.fork();
    if (fork_rc < 0) {
        _ = std.posix.system.close(slave_fd);
        return error.ForkFailed;
    }
    if (fork_rc == 0) {
        _ = std.posix.system.close(master_fd);

        _ = std.c.setsid();
        _ = std.c.setpgid(0, 0);
        _ = c_pty.ioctl(slave_fd, TIOCSCTTY_CMD, @as(c_ulong, 0));

        _ = std.c.dup2(slave_fd, std.posix.STDIN_FILENO);
        _ = std.c.dup2(slave_fd, std.posix.STDOUT_FILENO);
        _ = std.c.dup2(slave_fd, std.posix.STDERR_FILENO);
        if (slave_fd > 2) _ = std.posix.system.close(slave_fd);
        closeExtraFds();

        if (cwd_z) |dir_p| {
            if (std.c.chdir(dir_p) != 0) std.c._exit(126);
        }
        _ = std.c.execve(exe_z.ptr, argv_ptrs.ptr, envp_ptrs.ptr);
        std.c._exit(127);
    }

    _ = std.posix.system.close(slave_fd);
    _ = io;
    return .{
        .master_fd = master_fd,
        .pid = fork_rc,
    };
}

fn resolveExecutableZ(
    aa: std.mem.Allocator,
    program: []const u8,
    env: []const sandbox.EnvPair,
) ![:0]const u8 {
    if (program.len == 0 or hasNul(program)) return error.InvalidProgram;
    if (std.mem.indexOfScalar(u8, program, '/') != null) {
        return try aa.dupeSentinel(u8, program, 0);
    }

    var path_val: []const u8 = "/usr/local/bin:/usr/bin:/bin";
    for (env) |pair| {
        if (std.mem.eql(u8, pair.key, "PATH")) {
            path_val = pair.value;
            break;
        }
    }

    var it = std.mem.splitScalar(u8, path_val, ':');
    while (it.next()) |dir| {
        const base = if (dir.len == 0) "." else dir;
        const cand = try std.fmt.allocPrint(aa, "{s}/{s}\x00", .{ base, program });
        const cand_z: [:0]const u8 = cand[0 .. cand.len - 1 :0];
        if (std.c.access(cand_z.ptr, 1) == 0) {
            return cand_z;
        }
    }
    return error.ProgramNotFound;
}

fn buildArgvZSentinel(
    aa: std.mem.Allocator,
    program: []const u8,
    args: []const []const u8,
) ![:null]?[*:0]const u8 {
    const argv = try aa.allocSentinel(?[*:0]const u8, args.len + 1, null);
    argv[0] = (try aa.dupeSentinel(u8, program, 0)).ptr;
    for (args, 0..) |arg, idx| {
        if (hasNul(arg)) return error.InvalidArgument;
        argv[idx + 1] = (try aa.dupeSentinel(u8, arg, 0)).ptr;
    }
    return argv;
}

fn buildPtyEnvZ(
    aa: std.mem.Allocator,
    env: []const sandbox.EnvPair,
) ![:null]?[*:0]const u8 {
    var list: std.ArrayList(?[*:0]const u8) = .empty;
    var has_path = false;
    var has_term = false;

    for (env) |pair| {
        if (hasNul(pair.key) or hasNul(pair.value)) return error.InvalidEnv;
        if (std.mem.eql(u8, pair.key, "PATH")) has_path = true;
        if (std.mem.eql(u8, pair.key, "TERM")) has_term = true;
        const kv = try std.fmt.allocPrint(aa, "{s}={s}\x00", .{ pair.key, pair.value });
        const kv_z: [:0]const u8 = kv[0 .. kv.len - 1 :0];
        try list.append(aa, kv_z.ptr);
    }

    if (!has_path) try list.append(aa, "PATH=/usr/local/bin:/usr/bin:/bin");
    if (!has_term) try list.append(aa, "TERM=xterm-256color");

    const out = try aa.allocSentinel(?[*:0]const u8, list.items.len, null);
    @memcpy(out, list.items);
    return out;
}

fn buildHolderSelfEnvZ(
    aa: std.mem.Allocator,
    child_env: []const sandbox.EnvPair,
) ![:null]?[*:0]const u8 {
    var list: std.ArrayList(?[*:0]const u8) = .empty;
    var has_path = false;
    for (child_env) |pair| {
        if (std.mem.eql(u8, pair.key, "PATH") or
            std.mem.eql(u8, pair.key, "TMPDIR") or
            std.mem.eql(u8, pair.key, "HOME"))
        {
            if (hasNul(pair.value)) return error.InvalidEnv;
            if (std.mem.eql(u8, pair.key, "PATH")) has_path = true;
            const kv = try std.fmt.allocPrint(aa, "{s}={s}\x00", .{ pair.key, pair.value });
            const kv_z: [:0]const u8 = kv[0 .. kv.len - 1 :0];
            try list.append(aa, kv_z.ptr);
        }
    }
    if (!has_path) try list.append(aa, "PATH=/usr/local/bin:/usr/bin:/bin");
    const out = try aa.allocSentinel(?[*:0]const u8, list.items.len, null);
    @memcpy(out, list.items);
    return out;
}

fn writeFileAtomic0600Abs(
    io: std.Io,
    aa: std.mem.Allocator,
    abs_path: []const u8,
    data: []const u8,
) !void {
    const tmp_path = try std.fmt.allocPrint(aa, "{s}.tmp.{d}", .{ abs_path, std.c.getpid() });
    std.Io.Dir.cwd().deleteFile(io, tmp_path) catch {};

    const perms_0600 = std.Io.File.Permissions.fromMode(0o600);
    var file = try std.Io.Dir.cwd().createFile(io, tmp_path, .{
        .read = false,
        .truncate = true,
        .exclusive = true,
        .permissions = perms_0600,
    });
    errdefer std.Io.Dir.cwd().deleteFile(io, tmp_path) catch {};

    var closed = false;
    errdefer if (!closed) file.close(io);

    try file.writeStreamingAll(io, data);
    try file.setPermissions(io, perms_0600);
    try file.sync(io);
    file.close(io);
    closed = true;

    try std.Io.Dir.cwd().rename(tmp_path, std.Io.Dir.cwd(), abs_path, io);
}

fn redirectStdioToDevNull() void {
    const devnull: [:0]const u8 = "/dev/null";
    const fd = std.c.open(devnull.ptr, @as(std.c.O, .{ .ACCMODE = .RDWR }), @as(c_uint, 0));
    if (fd >= 0) {
        _ = std.c.dup2(fd, std.posix.STDIN_FILENO);
        _ = std.c.dup2(fd, std.posix.STDOUT_FILENO);
        _ = std.c.dup2(fd, std.posix.STDERR_FILENO);
        if (fd > 2) _ = std.posix.system.close(fd);
    }
}

fn closeExtraFds() void {
    var fd: std.posix.fd_t = 3;
    while (fd < 1024) : (fd += 1) {
        _ = std.posix.system.close(fd);
    }
}

fn killAndReapChild(pid: std.c.pid_t, pgid: std.c.pid_t) void {
    if (pgid > 0) {
        std.posix.kill(-pgid, .KILL) catch std.posix.kill(pid, .KILL) catch {};
    } else if (pid > 0) {
        std.posix.kill(pid, .KILL) catch {};
    }
    if (pid > 0) {
        var status: c_int = 0;
        while (true) {
            const rc = std.c.waitpid(pid, &status, 0);
            if (rc < 0 and std.posix.errno(rc) == .INTR) continue;
            break;
        }
    }
}

fn probeEchoEnabled(master_fd: std.posix.fd_t) bool {
    const attrs = std.posix.tcgetattr(master_fd) catch return true;
    return attrs.lflag.ECHO;
}

fn nowAwakeMs(io: std.Io) u64 {
    const ns = std.Io.Clock.awake.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

fn setCloexec(fd: std.posix.fd_t) void {
    _ = std.c.fcntl(fd, std.c.F.SETFD, @as(c_int, std.c.FD_CLOEXEC));
}

fn setNonblocking(fd: std.posix.fd_t) void {
    const flags = std.c.fcntl(fd, std.c.F.GETFL);
    if (flags >= 0) {
        const nonblock_bit: c_int = @bitCast(std.c.O{ .NONBLOCK = true });
        _ = std.c.fcntl(fd, std.c.F.SETFL, flags | nonblock_bit);
    }
}

fn setNoSigpipe(fd: std.posix.fd_t) void {
    if (@hasDecl(std.c.SO, "NOSIGPIPE")) {
        var one: c_int = 1;
        _ = std.c.setsockopt(fd, std.c.SOL.SOCKET, std.c.SO.NOSIGPIPE, &one, @sizeOf(c_int));
    }
}

fn hasNul(s: []const u8) bool {
    return std.mem.indexOfScalar(u8, s, 0) != null;
}

// =============================================================================
// Tests
// =============================================================================

test "ByteRing unit tests: push, wraparound overwrite, clamped replay, oversized push" {
    const gpa = std.testing.allocator;

    try std.testing.expectError(error.InvalidCapacity, ByteRing.init(gpa, 0));
    try std.testing.expectError(error.InvalidCapacity, ByteRing.init(gpa, MAX_RING_CAPACITY_BYTES + 1));

    var ring = try ByteRing.init(gpa, 8);
    defer ring.deinit(gpa);

    ring.push("abcd");
    try std.testing.expectEqual(@as(u64, 0), ring.base_seq);
    try std.testing.expectEqual(@as(u64, 4), ring.end_seq);

    var s1 = try ring.readFromAlloc(gpa, 0);
    defer s1.deinit(gpa);
    try std.testing.expectEqual(@as(u64, 0), s1.start_seq);
    try std.testing.expectEqualStrings("abcd", s1.bytes);

    // Push past capacity to exercise wraparound eviction: total pushed = 10 -> base_seq = 2
    ring.push("efghij");
    try std.testing.expectEqual(@as(u64, 2), ring.base_seq);
    try std.testing.expectEqual(@as(u64, 10), ring.end_seq);

    // from_seq < base_seq clamps cleanly to base_seq
    var s2 = try ring.readFromAlloc(gpa, 0);
    defer s2.deinit(gpa);
    try std.testing.expectEqual(@as(u64, 2), s2.start_seq);
    try std.testing.expectEqualStrings("cdefghij", s2.bytes);

    // Partial read from mid-ring across wraparound
    var s3 = try ring.readFromAlloc(gpa, 5);
    defer s3.deinit(gpa);
    try std.testing.expectEqual(@as(u64, 5), s3.start_seq);
    try std.testing.expectEqualStrings("fghij", s3.bytes);

    // Read at end_seq yields empty slice at end_seq
    var s4 = try ring.readFromAlloc(gpa, 999);
    defer s4.deinit(gpa);
    try std.testing.expectEqual(@as(u64, 10), s4.start_seq);
    try std.testing.expectEqual(@as(usize, 0), s4.bytes.len);

    // Single write larger than capacity keeps trailing `cap` bytes
    ring.push("0123456789ABCDEF");
    try std.testing.expectEqual(@as(u64, 18), ring.base_seq);
    try std.testing.expectEqual(@as(u64, 26), ring.end_seq);
    var s5 = try ring.readFromAlloc(gpa, 0);
    defer s5.deinit(gpa);
    try std.testing.expectEqual(@as(u64, 18), s5.start_seq);
    try std.testing.expectEqualStrings("89ABCDEF", s5.bytes);
}

test "holder wire protocol & BootstrapSpec codecs round-trip and reject invalid vectors" {
    const gpa = std.testing.allocator;

    const hdr_bytes = try encodeFrameHeader(.attach, 8);
    const decoded_hdr = try decodeFrameHeader(&hdr_bytes);
    try std.testing.expectEqual(Opcode.attach, decoded_hdr.op);
    try std.testing.expectEqual(@as(u32, 8), decoded_hdr.payload_len);

    try std.testing.expectError(error.PayloadTooLarge, encodeFrameHeader(.write, MAX_FRAME_PAYLOAD_BYTES + 1));

    var bad_hdr = hdr_bytes;
    bad_hdr[0] = 'X';
    try std.testing.expectError(error.BadMagic, decodeFrameHeader(&bad_hdr));
    bad_hdr = hdr_bytes;
    bad_hdr[2] = 99;
    try std.testing.expectError(error.UnsupportedVersion, decodeFrameHeader(&bad_hdr));
    bad_hdr = hdr_bytes;
    bad_hdr[3] = 0xfe;
    try std.testing.expectError(error.UnknownOpcode, decodeFrameHeader(&bad_hdr));
    try std.testing.expectError(error.Truncated, decodeFrameHeader(hdr_bytes[0..7]));

    const state: HolderState = .{
        .holder_gen = 42,
        .terminal_id = @splat(0xab),
        .pid = 12345,
        .pgid = 12345,
        .cols = 120,
        .rows = 40,
        .echo_enabled = true,
        .exited = false,
        .has_code = false,
        .exit_code = -1,
        .exit_signal = 0,
        .oldest_seq = 128,
        .latest_seq = 1024,
    };
    const encoded_st = encodeStatePayload(state);
    try std.testing.expectEqual(@as(usize, STATE_PAYLOAD_BYTES), encoded_st.len);
    const decoded_st = try decodeStatePayload(&encoded_st);
    try std.testing.expectEqual(state.holder_gen, decoded_st.holder_gen);
    try std.testing.expectEqualSlices(u8, &state.terminal_id, &decoded_st.terminal_id);
    try std.testing.expectEqual(state.pid, decoded_st.pid);
    try std.testing.expectEqual(state.pgid, decoded_st.pgid);
    try std.testing.expectEqual(state.cols, decoded_st.cols);
    try std.testing.expectEqual(state.rows, decoded_st.rows);
    try std.testing.expectEqual(state.echo_enabled, decoded_st.echo_enabled);
    try std.testing.expectEqual(state.oldest_seq, decoded_st.oldest_seq);
    try std.testing.expectEqual(state.latest_seq, decoded_st.latest_seq);

    var bad_st = encoded_st;
    bad_st[36] = 2; // invalid bool
    try std.testing.expectError(error.InvalidStatePayload, decodeStatePayload(&bad_st));

    const tok: [AUTH_TOKEN_BYTES]u8 = @splat(0x5c);
    const encoded_spec = try BootstrapSpec.encodeAlloc(gpa, .{
        .socket_path = "/tmp/test-holder.sock",
        .auth_token = tok,
        .holder_gen = 7,
        .terminal_id = @splat(0x11),
        .program = "/bin/sh",
        .args = &.{ "-c", "echo ok" },
        .cwd = "/tmp",
        .pty_size = .{ .cols = 80, .rows = 24 },
        .env = &.{.{ .key = "FOO", .value = "bar" }},
        .ring_capacity = 4096,
    });
    defer gpa.free(encoded_spec);

    var dec = try BootstrapSpec.decodeAlloc(gpa, encoded_spec);
    defer dec.deinit();
    try std.testing.expectEqualSlices(u8, &tok, &dec.opts.auth_token);
    try std.testing.expectEqualStrings("/bin/sh", dec.opts.program);
    try std.testing.expectEqual(@as(usize, 2), dec.opts.args.len);
    try std.testing.expectEqualStrings("bar", dec.opts.env[0].value);
}

test "fuzz holder decodeFrameHeader, decodeStatePayload, and BootstrapSpec" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            const slice = buf[0..n];
            _ = decodeFrameHeader(slice) catch {};
            _ = decodeStatePayload(slice) catch {};
            if (BootstrapSpec.decodeAlloc(std.testing.allocator, slice)) |dec_const| {
                var dec = dec_const;
                dec.deinit();
            } else |_| {}
        }
    }.testOne, .{});
}

fn collectUntilSubstring(
    io: std.Io,
    gpa: std.mem.Allocator,
    client: *HolderClient,
    acc: *std.ArrayList(u8),
    last_seq: *u64,
    needle: []const u8,
    timeout_ms: u64,
) !void {
    const deadline_ms = nowAwakeMs(io) + timeout_ms;
    while (std.mem.indexOf(u8, acc.items, needle) == null) {
        const now = nowAwakeMs(io);
        if (now >= deadline_ms) return error.TimedOutWaitingForNeedle;
        const step_ms: i32 = @intCast(@min(@as(u64, 500), deadline_ms - now));
        var ev = (try client.readNextEvent(step_ms)) orelse return error.UnexpectedEof;
        defer ev.deinit(gpa);
        switch (ev) {
            .output => |o| {
                try acc.appendSlice(gpa, o.data);
                last_seq.* = o.start_seq + o.data.len;
            },
            .exited => return error.ChildExitedUnexpectedly,
        }
    }
}

test "HolderServer thread-mode E2E: wrong token rejected, disconnect preserves child, ByteRing replay & reclaim" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var rand_bytes: [8]u8 = undefined;
    std.Io.random(io, &rand_bytes);
    const hex_id = std.fmt.bytesToHex(rand_bytes, .lower);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ht3-{s}.sock", .{hex_id});
    defer {
        std.Io.Dir.cwd().deleteFile(io, sock_path) catch {};
        gpa.free(sock_path);
    }

    var auth_token: [AUTH_TOKEN_BYTES]u8 = undefined;
    std.Io.random(io, &auth_token);
    defer std.crypto.secureZero(u8, &auth_token);

    const terminal_id: [16]u8 = @splat(0x3a);
    const sh_script =
        "stty -echo 2>/dev/null || true; " ++
        "printf 'holder_boot_ok\\n'; " ++
        "(sleep 0.15; printf 'bg_while_detached\\n') & " ++
        "while IFS= read -r line; do printf 'reclaimed:%s\\n' \"$line\"; done";

    var srv = try HolderServer.startThread(io, gpa, .{
        .socket_path = sock_path,
        .auth_token = auth_token,
        .holder_gen = 99,
        .terminal_id = terminal_id,
        .program = "/bin/sh",
        .args = &.{ "-c", sh_script },
        .ring_capacity = 64 * 1024,
    });
    defer srv.deinit();

    // Verify UDS 0600 permissions
    const st = try std.Io.Dir.cwd().statFile(io, sock_path, .{ .follow_symlinks = false });
    try std.testing.expectEqual(@as(u32, 0o600), @as(u32, @intCast(st.permissions.toMode() & 0o777)));

    // Reject wrong auth_token
    var bad_token = auth_token;
    bad_token[0] ^= 0xff;
    try std.testing.expectError(error.AuthenticationFailed, HolderClient.connect(io, gpa, sock_path, bad_token));

    // Daemon #1 connects, attaches, receives initial output, then crashes/disconnects via `deinit()`
    var d1_pid: i32 = 0;
    var last_seq: u64 = 0;
    {
        var d1 = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 99, terminal_id);
        defer d1.deinit();

        d1_pid = d1.state().pid;
        try std.testing.expect(d1_pid > 0);

        try d1.attach(0);
        var buf1: std.ArrayList(u8) = .empty;
        defer buf1.deinit(gpa);
        try collectUntilSubstring(io, gpa, d1, &buf1, &last_seq, "holder_boot_ok", 5_000);
    }

    // Daemon #2 restarts, reconnects, waits until background output enters ByteRing, and reclaims cleanly
    var d2 = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 99, terminal_id);
    defer d2.deinit();

    try std.testing.expectEqual(d1_pid, d2.state().pid);

    const poll_deadline = nowAwakeMs(io) + 3_000;
    while (true) {
        const cur = try d2.queryState();
        if (cur.latest_seq > last_seq) break;
        if (nowAwakeMs(io) >= poll_deadline) return error.BackgroundOutputDidNotArrive;
        std.Io.sleep(io, .{ .nanoseconds = 15 * std.time.ns_per_ms }, .awake) catch {};
    }

    try d2.attach(last_seq);
    var buf2: std.ArrayList(u8) = .empty;
    defer buf2.deinit(gpa);

    try collectUntilSubstring(io, gpa, d2, &buf2, &last_seq, "bg_while_detached", 5_000);

    try d2.resize(100, 32);
    const resized_st = try d2.queryState();
    try std.testing.expectEqual(@as(u16, 100), resized_st.cols);
    try std.testing.expectEqual(@as(u16, 32), resized_st.rows);

    try d2.write("after-restart\n");
    try collectUntilSubstring(io, gpa, d2, &buf2, &last_seq, "reclaimed:after-restart", 5_000);

    try d2.shutdown(true);
}

test "HolderServer detached OS process (fork + setsid) E2E: spec deleted, cross-process reclaim & clean waitpid" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var rand_bytes: [8]u8 = undefined;
    std.Io.random(io, &rand_bytes);
    const hex_id = std.fmt.bytesToHex(rand_bytes, .lower);

    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ht4-{s}.sock", .{hex_id});
    defer {
        std.Io.Dir.cwd().deleteFile(io, sock_path) catch {};
        gpa.free(sock_path);
    }
    const spec_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ht4-{s}.spec", .{hex_id});
    defer {
        std.Io.Dir.cwd().deleteFile(io, spec_path) catch {};
        gpa.free(spec_path);
    }

    var auth_token: [AUTH_TOKEN_BYTES]u8 = undefined;
    std.Io.random(io, &auth_token);
    defer std.crypto.secureZero(u8, &auth_token);

    const terminal_id: [16]u8 = @splat(0x7c);
    const opts: HolderSpawnOptions = .{
        .socket_path = sock_path,
        .auth_token = auth_token,
        .holder_gen = 404,
        .terminal_id = terminal_id,
        .program = "/bin/sh",
        .args = &.{
            "-c",
            "stty -echo 2>/dev/null || true; printf 'proc_boot_ok\\n'; while IFS= read -r l; do printf 'pong:%s\\n' \"$l\"; done",
        },
        .ring_capacity = 64 * 1024,
    };

    const spec_bytes = try BootstrapSpec.encodeAlloc(gpa, opts);
    defer {
        std.crypto.secureZero(u8, spec_bytes);
        gpa.free(spec_bytes);
    }
    var aa_tmp = std.heap.ArenaAllocator.init(gpa);
    defer aa_tmp.deinit();
    try writeFileAtomic0600Abs(io, aa_tmp.allocator(), spec_path, spec_bytes);

    const spec_st = try std.Io.Dir.cwd().statFile(io, spec_path, .{ .follow_symlinks = false });
    try std.testing.expectEqual(@as(u32, 0o600), @as(u32, @intCast(spec_st.permissions.toMode() & 0o777)));

    const fork_rc = std.c.fork();
    try std.testing.expect(fork_rc >= 0);

    if (fork_rc == 0) {
        _ = std.c.setsid();
        redirectStdioToDevNull();
        var child_io_threaded: std.Io.Threaded = .init(std.heap.c_allocator, .{});
        const exit_code = runHolderEntry(child_io_threaded.io(), std.heap.c_allocator, &.{ "--spec", spec_path }) catch {
            child_io_threaded.deinit();
            std.c._exit(1);
        };
        child_io_threaded.deinit();
        std.c._exit(exit_code);
    }

    const holder_pid: std.c.pid_t = fork_rc;
    var reaped_in_test = false;
    defer if (!reaped_in_test) {
        killAndReapChild(holder_pid, holder_pid);
    };

    try std.testing.expect(holder_pid != std.c.getpid());
    try waitForHolderReady(io, holder_pid, sock_path, 5_000);

    // Spec file must have been deleted immediately upon holder startup.
    try std.testing.expectError(
        error.FileNotFound,
        std.Io.Dir.cwd().statFile(io, spec_path, .{ .follow_symlinks = false }),
    );

    // Daemon #1 attaches across OS processes, then drops connection
    var pty_pid: i32 = 0;
    var last_seq: u64 = 0;
    {
        var d1 = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 404, terminal_id);
        defer d1.deinit();

        pty_pid = d1.state().pid;
        try std.testing.expect(pty_pid > 0);
        try std.testing.expect(pty_pid != holder_pid);

        try d1.attach(0);
        var buf1: std.ArrayList(u8) = .empty;
        defer buf1.deinit(gpa);
        try collectUntilSubstring(io, gpa, d1, &buf1, &last_seq, "proc_boot_ok", 5_000);
    }

    // Daemon #2 reconnects across OS processes and reclaims live PTY
    {
        var d2 = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 404, terminal_id);
        defer d2.deinit();

        try std.testing.expectEqual(pty_pid, d2.state().pid);
        try d2.attach(last_seq);

        try d2.write("ping-cross-proc\n");
        var buf2: std.ArrayList(u8) = .empty;
        defer buf2.deinit(gpa);
        try collectUntilSubstring(io, gpa, d2, &buf2, &last_seq, "pong:ping-cross-proc", 5_000);

        try d2.shutdown(true);
    }

    var status: c_int = 0;
    const wrc = std.c.waitpid(holder_pid, &status, 0);
    try std.testing.expectEqual(holder_pid, wrc);
    reaped_in_test = true;

    const ustat: u32 = @bitCast(status);
    try std.testing.expect(std.c.W.IFEXITED(ustat));
    try std.testing.expectEqual(@as(u32, 0), std.c.W.EXITSTATUS(ustat));

    // Socket file must have been unlinked cleanly by holder exit.
    try std.testing.expectError(
        error.FileNotFound,
        std.Io.Dir.cwd().statFile(io, sock_path, .{ .follow_symlinks = false }),
    );
}

test "HolderServer hot handoff while attached, child exit while detached, signal, and spec cleanup" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    // Verify runHolderEntry deletes corrupt spec files immediately on error.
    try tmp.dir.writeFile(io, .{ .sub_path = "bad.spec", .data = "BAD!" });
    const tmp_abs = try tmp.dir.realPathFileAlloc(io, ".", gpa);
    defer gpa.free(tmp_abs);
    const bad_spec_path = try std.fmt.allocPrint(gpa, "{s}/bad.spec", .{tmp_abs});
    defer gpa.free(bad_spec_path);

    try std.testing.expectError(error.InvalidHolderArgs, runHolderEntry(io, gpa, &.{}));
    try std.testing.expectError(error.InvalidBootstrapSpec, runHolderEntry(io, gpa, &.{ "--spec", bad_spec_path }));
    try std.testing.expectError(error.FileNotFound, tmp.dir.statFile(io, "bad.spec", .{ .follow_symlinks = false }));

    var rand_bytes: [8]u8 = undefined;
    std.Io.random(io, &rand_bytes);
    const hex_id = std.fmt.bytesToHex(rand_bytes, .lower);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ht5-{s}.sock", .{hex_id});
    defer {
        std.Io.Dir.cwd().deleteFile(io, sock_path) catch {};
        gpa.free(sock_path);
    }

    var auth_token: [AUTH_TOKEN_BYTES]u8 = undefined;
    std.Io.random(io, &auth_token);
    defer std.crypto.secureZero(u8, &auth_token);

    const terminal_id: [16]u8 = @splat(0x55);
    var srv = try HolderServer.startThread(io, gpa, .{
        .socket_path = sock_path,
        .auth_token = auth_token,
        .holder_gen = 777,
        .terminal_id = terminal_id,
        .program = "/bin/sh",
        .args = &.{
            "-c",
            "stty -echo 2>/dev/null || true; printf 'handoff_boot\\n'; IFS= read -r _; printf 'before_exit_42\\n'; exit 42",
        },
        .ring_capacity = 32 * 1024,
    });
    defer srv.deinit();

    // Daemon #1 connects & stays attached while Daemon #2 performs live hot handoff!
    var d1 = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 777, terminal_id);
    defer d1.deinit();
    try d1.attach(0);

    var seq1: u64 = 0;
    var buf1: std.ArrayList(u8) = .empty;
    defer buf1.deinit(gpa);
    try collectUntilSubstring(io, gpa, d1, &buf1, &seq1, "handoff_boot", 5_000);

    // Daemon #2 attaches BEFORE Daemon #1 disconnects -> Daemon #1 must be disconnected without killing child
    {
        var d2 = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 777, terminal_id);
        defer d2.deinit();
        try d2.attach(seq1);

        // Old Daemon #1 sees clean socket EOF/disconnect.
        while (true) {
            const old_ev = d1.readNextEvent(1_000) catch |err| switch (err) {
                error.UnexpectedEof => break,
                else => return err,
            };
            if (old_ev == null) break;
            var owned = old_ev.?;
            owned.deinit(gpa);
        }

        // Trigger child self-exit(42), then disconnect d2 before reading output/exit!
        try d2.write("go\n");
    }

    // Daemon #3 connects after child exited while detached -> queryState & attach observe exit code 42!
    var d3 = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 777, terminal_id);
    defer d3.deinit();

    const deadline = nowAwakeMs(io) + 3_000;
    while (true) {
        const st = try d3.queryState();
        if (st.exited) {
            try std.testing.expect(st.has_code);
            try std.testing.expectEqual(@as(i32, 42), st.exit_code);
            break;
        }
        if (nowAwakeMs(io) >= deadline) return error.ChildDidNotExit;
        std.Io.sleep(io, .{ .nanoseconds = 15 * std.time.ns_per_ms }, .awake) catch {};
    }

    try d3.attach(seq1);
    var seen_output = false;
    var seen_exit = false;
    var out3: std.ArrayList(u8) = .empty;
    defer out3.deinit(gpa);
    while (!(seen_output and seen_exit)) {
        var ev = (try d3.readNextEvent(2_000)) orelse break;
        defer ev.deinit(gpa);
        switch (ev) {
            .output => |o| {
                try out3.appendSlice(gpa, o.data);
                if (std.mem.indexOf(u8, out3.items, "before_exit_42") != null) seen_output = true;
            },
            .exited => |ex| {
                try std.testing.expect(ex.has_code);
                try std.testing.expectEqual(@as(i32, 42), ex.exit_code);
                seen_exit = true;
            },
        }
    }
    try std.testing.expect(seen_output);
    try std.testing.expect(seen_exit);
    try d3.shutdown(false);
}

test "HolderServer signal delivery terminates child cleanly with exit_signal recorded" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var rand_bytes: [8]u8 = undefined;
    std.Io.random(io, &rand_bytes);
    const hex_id = std.fmt.bytesToHex(rand_bytes, .lower);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-ht6-{s}.sock", .{hex_id});
    defer {
        std.Io.Dir.cwd().deleteFile(io, sock_path) catch {};
        gpa.free(sock_path);
    }

    var auth_token: [AUTH_TOKEN_BYTES]u8 = undefined;
    std.Io.random(io, &auth_token);
    defer std.crypto.secureZero(u8, &auth_token);

    const terminal_id: [16]u8 = @splat(0x66);
    var srv = try HolderServer.startThread(io, gpa, .{
        .socket_path = sock_path,
        .auth_token = auth_token,
        .holder_gen = 888,
        .terminal_id = terminal_id,
        .program = "/bin/sh",
        .args = &.{ "-c", "sleep 30" },
    });
    defer srv.deinit();

    var cl = try HolderClient.connectExpected(io, gpa, sock_path, auth_token, 888, terminal_id);
    defer cl.deinit();
    try cl.attach(0);
    try cl.signal(.sigterm, true);

    while (true) {
        var ev = (try cl.readNextEvent(3_000)) orelse return error.UnexpectedEof;
        defer ev.deinit(gpa);
        switch (ev) {
            .output => {},
            .exited => |ex| {
                try std.testing.expect(!ex.has_code);
                try std.testing.expectEqual(@as(i32, @intCast(@backingInt(std.posix.SIG.TERM))), ex.exit_signal);
                break;
            },
        }
    }
    try cl.shutdown(false);
}
