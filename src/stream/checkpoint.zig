//! RFC-0002 & RFC-0005: Viewport-First 20ms attach checkpoints (`< 8 KiB` target)
//! and lazy `Bulk(-1)` scrollback history pagination.

const std = @import("std");
const codec = @import("codec.zig");

pub const VIEWPORT_FIRST_TARGET_BYTES: usize = 8 * 1024;

/// 32-bit packed terminal mode flags synchronized on attach / checkpoint / mode change.
pub const VtModeBits = packed struct(u32) {
    alt_screen: bool = false,
    bracketed_paste: bool = false,
    app_cursor_keys: bool = false,
    focus_events: bool = false,
    mouse_sgr: bool = false,
    synchronized_output: bool = false,
    auto_wrap: bool = true,
    cursor_visible: bool = true,
    origin_mode: bool = false,
    app_keypad: bool = false,
    echo: bool = true,
    grapheme_cluster_2027: bool = false,
    theme_sync_2031: bool = false,
    inband_resize_2048: bool = false,
    _reserved: u18 = 0,

    pub fn toU32(self: VtModeBits) u32 {
        return @bitCast(self);
    }

    pub fn fromU32(raw: u32) VtModeBits {
        return @bitCast(raw);
    }

    pub fn eql(a: VtModeBits, b: VtModeBits) bool {
        return a.toU32() == b.toU32();
    }
};

pub const CheckpointBuildParams = struct {
    cols: u16,
    rows: u16,
    cursor_col: u16,
    cursor_row: u16,
    modes: VtModeBits = .{},
    scrollback_total_lines: u64 = 0,
    ansi_viewport: []const u8,
};

/// Compact initial viewport checkpoint sent immediately on `proc.attach`.
pub const ViewportCheckpoint = struct {
    cols: u16,
    rows: u16,
    cursor_col: u16,
    cursor_row: u16,
    modes: VtModeBits,
    scrollback_total_lines: u64,
    encoding: codec.WireEncoding,
    payload: []u8,

    pub fn build(
        gpa: std.mem.Allocator,
        params: CheckpointBuildParams,
    ) codec.CodecError!ViewportCheckpoint {
        const frame = try codec.encodePayload(gpa, params.ansi_viewport);
        return .{
            .cols = params.cols,
            .rows = params.rows,
            .cursor_col = params.cursor_col,
            .cursor_row = params.cursor_row,
            .modes = params.modes,
            .scrollback_total_lines = params.scrollback_total_lines,
            .encoding = frame.encoding,
            .payload = frame.payload,
        };
    }

    pub fn deinit(self: *ViewportCheckpoint, gpa: std.mem.Allocator) void {
        gpa.free(self.payload);
        self.* = undefined;
    }

    pub fn decodeViewport(self: *const ViewportCheckpoint, gpa: std.mem.Allocator) codec.CodecError![]u8 {
        return try codec.decodePayload(gpa, self.encoding, self.payload);
    }

    pub fn exceedsFastFirstFrameBudget(self: *const ViewportCheckpoint) bool {
        return self.payload.len > VIEWPORT_FIRST_TARGET_BYTES;
    }
};

/// Paginated scrollback history slice delivered lazily over `Bulk(-1)`.
pub const HistoryPage = struct {
    start_line: u64,
    line_count: u32,
    total_lines: u64,
    has_more: bool,
    encoding: codec.WireEncoding,
    payload: []u8,

    /// Builds a compressed history page slicing `[start..end]` from `lines`,
    /// paging backwards from `lines.len - offset_from_bottom`.
    pub fn build(
        gpa: std.mem.Allocator,
        lines: []const []const u8,
        offset_from_bottom: usize,
        page_lines: usize,
    ) codec.CodecError!HistoryPage {
        const total = lines.len;
        const end = total -| offset_from_bottom;
        const count = @min(page_lines, end);
        const start = end - count;

        var aw: std.Io.Writer.Allocating = .init(gpa);
        defer aw.deinit();
        for (lines[start..end], 0..) |line, idx| {
            if (idx > 0) aw.writer.writeByte('\n') catch return error.OutOfMemory;
            aw.writer.writeAll(line) catch return error.OutOfMemory;
        }

        const frame = try codec.encodePayload(gpa, aw.written());
        return .{
            .start_line = @intCast(start),
            .line_count = @intCast(count),
            .total_lines = @intCast(total),
            .has_more = start > 0,
            .encoding = frame.encoding,
            .payload = frame.payload,
        };
    }

    pub fn deinit(self: *HistoryPage, gpa: std.mem.Allocator) void {
        gpa.free(self.payload);
        self.* = undefined;
    }

    pub fn decodeText(self: *const HistoryPage, gpa: std.mem.Allocator) codec.CodecError![]u8 {
        return try codec.decodePayload(gpa, self.encoding, self.payload);
    }
};

test "VtModeBits packed struct(u32) roundtrips bitfields" {
    const modes: VtModeBits = .{
        .alt_screen = true,
        .bracketed_paste = true,
        .mouse_sgr = true,
        .echo = false,
        .grapheme_cluster_2027 = true,
    };
    const raw = modes.toU32();
    const restored = VtModeBits.fromU32(raw);
    try std.testing.expect(modes.eql(restored));
    try std.testing.expect(restored.alt_screen);
    try std.testing.expect(!restored.echo);
    try std.testing.expect(restored.grapheme_cluster_2027);
}

test "ViewportCheckpoint and HistoryPage compress, check budget, and paginate cleanly" {
    const gpa = std.testing.allocator;

    const small_vp = "\x1b[2J\x1b[H$ ls\nREADME.md\n";
    var cp = try ViewportCheckpoint.build(gpa, .{
        .cols = 80,
        .rows = 24,
        .cursor_col = 0,
        .cursor_row = 2,
        .modes = .{ .bracketed_paste = true },
        .scrollback_total_lines = 120,
        .ansi_viewport = small_vp,
    });
    defer cp.deinit(gpa);
    try std.testing.expect(!cp.exceedsFastFirstFrameBudget());
    const decoded_vp = try cp.decodeViewport(gpa);
    defer gpa.free(decoded_vp);
    try std.testing.expectEqualStrings(small_vp, decoded_vp);

    // Budget exceeded check with incompressible random > 8 KiB
    var prng = std.Random.DefaultPrng.init(0x99887766);
    var big_vp: [VIEWPORT_FIRST_TARGET_BYTES + 2048]u8 = undefined;
    prng.fill(&big_vp);
    var big_cp = try ViewportCheckpoint.build(gpa, .{
        .cols = 200,
        .rows = 60,
        .cursor_col = 0,
        .cursor_row = 0,
        .ansi_viewport = &big_vp,
    });
    defer big_cp.deinit(gpa);
    try std.testing.expect(big_cp.exceedsFastFirstFrameBudget());

    // History pagination
    const lines = [_][]const u8{ "line0", "line1", "line2", "line3", "line4" };
    var p1 = try HistoryPage.build(gpa, &lines, 0, 2);
    defer p1.deinit(gpa);
    try std.testing.expectEqual(@as(u64, 3), p1.start_line);
    try std.testing.expectEqual(@as(u32, 2), p1.line_count);
    try std.testing.expectEqual(@as(u64, 5), p1.total_lines);
    try std.testing.expect(p1.has_more);
    const p1_text = try p1.decodeText(gpa);
    defer gpa.free(p1_text);
    try std.testing.expectEqualStrings("line3\nline4", p1_text);

    var p2 = try HistoryPage.build(gpa, &lines, 2, 10);
    defer p2.deinit(gpa);
    try std.testing.expectEqual(@as(u64, 0), p2.start_line);
    try std.testing.expectEqual(@as(u32, 3), p2.line_count);
    try std.testing.expect(!p2.has_more);
    const p2_text = try p2.decodeText(gpa);
    defer gpa.free(p2_text);
    try std.testing.expectEqualStrings("line0\nline1\nline2", p2_text);
}
