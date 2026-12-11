//! RFC-0001, RFC-0002 & RFC-0005: Pure deterministic 120Hz `FrameBatcher` with
//! DEC Mode 2026 (`CSI ? 2026 h/l`) atomic frame batching, 8ms burst coalescing,
//! and zero-delay interactive typing passthrough.
//!
//! Zero ambient wall clocks: all timing enters via explicit `now_ms: u64`.

const std = @import("std");
const codec = @import("codec.zig");

pub const SYNC_2026_TIMEOUT_MS: u64 = 32;
pub const BURST_BATCH_WINDOW_MS: u64 = 8;
pub const MAX_BATCH_BYTES: usize = 64 * 1024;

pub const FrameBatcher = struct {
    const CsiState = enum {
        ground,
        esc,
        csi_entry,
        csi_priv,
    };

    buf: std.ArrayList(u8) = .empty,
    sync_2026_active: bool = false,
    batch_start_ms: ?u64 = null,
    last_flush_ms: u64 = 0,
    has_flushed: bool = false,

    csi_state: CsiState = .ground,
    csi_param_buf: [16]u8 = undefined,
    csi_param_len: usize = 0,

    pub const empty: FrameBatcher = .{};

    pub fn deinit(self: *FrameBatcher, gpa: std.mem.Allocator) void {
        self.buf.deinit(gpa);
        self.* = .empty;
    }

    pub fn isSyncActive(self: *const FrameBatcher) bool {
        return self.sync_2026_active;
    }

    pub fn bufferedLen(self: *const FrameBatcher) usize {
        return self.buf.items.len;
    }

    /// Returns the absolute monotonic timestamp when buffered bytes MUST flush, or `null` if empty.
    pub fn nextDeadlineMs(self: *const FrameBatcher) ?u64 {
        if (self.buf.items.len == 0) return null;
        const start = self.batch_start_ms orelse return null;
        const window = if (self.sync_2026_active) SYNC_2026_TIMEOUT_MS else BURST_BATCH_WINDOW_MS;
        return start +| window;
    }

    /// Appends `chunk` at `now_ms` and returns a flushed frame slice if ready, or `null` if buffered.
    pub fn push(
        self: *FrameBatcher,
        gpa: std.mem.Allocator,
        chunk: []const u8,
        now_ms: u64,
    ) std.mem.Allocator.Error!?[]u8 {
        if (chunk.len == 0) return try self.pollFlush(gpa, now_ms);

        const was_empty = self.buf.items.len == 0;
        const was_sync = self.sync_2026_active;
        const saw_esu = self.scanMode2026(chunk);

        try self.buf.appendSlice(gpa, chunk);
        if (self.batch_start_ms == null) {
            self.batch_start_ms = now_ms;
        }

        // 1. Overflow cap (64 KiB) flushes immediately in all modes to bound memory.
        if (self.buf.items.len >= MAX_BATCH_BYTES) {
            return try self.flushNow(gpa, now_ms);
        }

        // 2. While synchronized output (DEC Mode 2026) remains active, hold until ESU or 32ms timeout.
        if (self.sync_2026_active) {
            if (now_ms >= self.batch_start_ms.? +| SYNC_2026_TIMEOUT_MS) {
                return try self.flushNow(gpa, now_ms);
            }
            return null;
        }

        // 3. ESU (`CSI ? 2026 l`) just closed an atomic frame -> flush immediately.
        if ((was_sync or saw_esu) and !self.sync_2026_active) {
            return try self.flushNow(gpa, now_ms);
        }

        // 4. Zero-delay interactive typing fast path:
        //    empty backlog, < 256B single packet, >= 8ms since last flush (or first flush ever),
        //    and not holding a partial `CSI ? 2026` prefix split mid-chunk.
        if (was_empty and
            chunk.len < codec.RAW_THRESHOLD_BYTES and
            !self.isPendingMode2026Prefix() and
            (!self.has_flushed or now_ms -| self.last_flush_ms >= BURST_BATCH_WINDOW_MS))
        {
            return try self.flushNow(gpa, now_ms);
        }

        // 5. Burst batch window elapsed.
        if (now_ms >= self.batch_start_ms.? +| BURST_BATCH_WINDOW_MS) {
            return try self.flushNow(gpa, now_ms);
        }

        return null;
    }

    /// Flushes buffered output if its 8ms (or 32ms in Mode 2026) deadline has arrived.
    pub fn pollFlush(
        self: *FrameBatcher,
        gpa: std.mem.Allocator,
        now_ms: u64,
    ) std.mem.Allocator.Error!?[]u8 {
        const deadline = self.nextDeadlineMs() orelse return null;
        if (now_ms >= deadline) {
            return try self.flushNow(gpa, now_ms);
        }
        return null;
    }

    /// Unconditionally flushes any buffered bytes immediately and resets the batch timer.
    pub fn flushNow(
        self: *FrameBatcher,
        gpa: std.mem.Allocator,
        now_ms: u64,
    ) std.mem.Allocator.Error!?[]u8 {
        if (self.buf.items.len == 0) return null;
        const owned = try self.buf.toOwnedSlice(gpa);
        self.batch_start_ms = null;
        self.last_flush_ms = now_ms;
        self.has_flushed = true;
        return owned;
    }

    fn scanMode2026(self: *FrameBatcher, chunk: []const u8) bool {
        var saw_esu = false;
        for (chunk) |b| {
            switch (self.csi_state) {
                .ground => {
                    if (b == 0x1b) self.csi_state = .esc;
                },
                .esc => {
                    if (b == '[') {
                        self.csi_state = .csi_entry;
                    } else if (b == 0x1b) {
                        self.csi_state = .esc;
                    } else {
                        self.csi_state = .ground;
                    }
                },
                .csi_entry => {
                    if (b == '?') {
                        self.csi_state = .csi_priv;
                        self.csi_param_len = 0;
                    } else if (b == 0x1b) {
                        self.csi_state = .esc;
                    } else {
                        self.csi_state = .ground;
                    }
                },
                .csi_priv => {
                    if ((b >= '0' and b <= '9') or b == ';') {
                        if (self.csi_param_len < self.csi_param_buf.len) {
                            self.csi_param_buf[self.csi_param_len] = b;
                            self.csi_param_len += 1;
                        }
                    } else if (b == 'h' or b == 'l') {
                        const params = self.csi_param_buf[0..self.csi_param_len];
                        if (paramsContain2026(params)) {
                            if (b == 'h') {
                                self.sync_2026_active = true;
                            } else {
                                self.sync_2026_active = false;
                                saw_esu = true;
                            }
                        }
                        self.csi_state = .ground;
                    } else if (b == 0x1b) {
                        self.csi_state = .esc;
                    } else {
                        self.csi_state = .ground;
                    }
                },
            }
        }
        return saw_esu;
    }

    fn isPendingMode2026Prefix(self: *const FrameBatcher) bool {
        if (self.csi_state != .csi_priv) return false;
        const params = self.csi_param_buf[0..self.csi_param_len];
        return params.len <= 4 and std.mem.startsWith(u8, "2026", params);
    }

    fn paramsContain2026(params: []const u8) bool {
        var it = std.mem.splitScalar(u8, params, ';');
        while (it.next()) |p| {
            if (std.mem.eql(u8, p, "2026")) return true;
        }
        return false;
    }
};

test "FrameBatcher provides 0ms interactive echo, 8ms burst batching, and 64 KiB cap" {
    const gpa = std.testing.allocator;
    var batcher: FrameBatcher = .empty;
    defer batcher.deinit(gpa);

    try std.testing.expectEqual(@as(?u64, null), batcher.nextDeadlineMs());

    // First interactive keystroke (< 256B) flushes immediately at t=100
    const k1 = (try batcher.push(gpa, "a", 100)).?;
    defer gpa.free(k1);
    try std.testing.expectEqualStrings("a", k1);
    try std.testing.expectEqual(@as(?u64, null), batcher.nextDeadlineMs());

    // Rapid burst at t=101, t=104 enters 8ms batch window (deadline = 101 + 8 = 109)
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.push(gpa, "b", 101));
    try std.testing.expectEqual(@as(?u64, 109), batcher.nextDeadlineMs());
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.push(gpa, "c", 104));
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.pollFlush(gpa, 108));

    const burst = (try batcher.pollFlush(gpa, 109)).?;
    defer gpa.free(burst);
    try std.testing.expectEqualStrings("bc", burst);
    try std.testing.expectEqual(@as(?u64, null), batcher.nextDeadlineMs());

    // After >= 8ms idle gap (109 + 8 = 117), single keystroke flushes with 0ms delay again
    const k2 = (try batcher.push(gpa, "d", 117)).?;
    defer gpa.free(k2);
    try std.testing.expectEqualStrings("d", k2);

    // >= 256B single chunk enters 8ms window, and >= 64 KiB forces immediate flush
    const med: [codec.RAW_THRESHOLD_BYTES]u8 = @splat('x');
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.push(gpa, &med, 200));
    try std.testing.expectEqual(@as(?u64, 208), batcher.nextDeadlineMs());

    const big: [MAX_BATCH_BYTES]u8 = @splat('y');
    const flushed_big = (try batcher.push(gpa, &big, 201)).?;
    defer gpa.free(flushed_big);
    try std.testing.expectEqual(med.len + big.len, flushed_big.len);
}

test "FrameBatcher holds DEC Mode 2026 atomic frames across chunk splits and enforces 32ms timeout" {
    const gpa = std.testing.allocator;
    var batcher: FrameBatcher = .empty;
    defer batcher.deinit(gpa);

    // Split `CSI ? 2026 h` across two chunks
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.push(gpa, "\x1b[?20", 10));
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.push(gpa, "26hframe1", 11));
    try std.testing.expect(batcher.isSyncActive());
    try std.testing.expectEqual(@as(?u64, 10 + SYNC_2026_TIMEOUT_MS), batcher.nextDeadlineMs());

    // Not flushed at 8ms (t=19) because Mode 2026 is active
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.pollFlush(gpa, 25));

    // ESU (`\x1b[?2026l`) triggers immediate atomic flush
    const atomic = (try batcher.push(gpa, "-end\x1b[?2026l", 26)).?;
    defer gpa.free(atomic);
    try std.testing.expect(!batcher.isSyncActive());
    try std.testing.expectEqualStrings("\x1b[?2026hframe1-end\x1b[?2026l", atomic);

    // Missing ESU hits 32ms anti-starvation timeout
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.push(gpa, "\x1b[?2026hstuck", 100));
    try std.testing.expectEqual(@as(?[]u8, null), try batcher.pollFlush(gpa, 131));
    const timed_out = (try batcher.pollFlush(gpa, 132)).?;
    defer gpa.free(timed_out);
    try std.testing.expectEqualStrings("\x1b[?2026hstuck", timed_out);
}
