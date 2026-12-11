//! Minimal Ring 0 terminal dimensions, attachment identity, and key input primitives.

const std = @import("std");
const ids = @import("ids.zig");

pub const TerminalAttachmentId = ids.TerminalAttachmentId;

pub const TerminalRole = enum(u8) {
    observer = 0,
    controller = 1,

    pub fn asStr(self: TerminalRole) []const u8 {
        return switch (self) {
            .observer => "observer",
            .controller => "controller",
        };
    }

    pub fn fromStr(s: []const u8) ?TerminalRole {
        if (std.mem.eql(u8, s, "observer")) return .observer;
        if (std.mem.eql(u8, s, "controller")) return .controller;
        return null;
    }

    pub fn format(self: TerminalRole, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll(self.asStr());
    }
};

pub const PtySize = struct {
    cols: u16 = 80,
    rows: u16 = 24,

    pub const default: PtySize = .{ .cols = 80, .rows = 24 };

    pub fn isValid(self: PtySize) bool {
        return self.cols >= 1 and self.cols <= 1000 and
            self.rows >= 1 and self.rows <= 1000 and
            @as(usize, self.cols) * @as(usize, self.rows) <= 262_144;
    }

    pub fn eql(a: PtySize, b: PtySize) bool {
        return a.cols == b.cols and a.rows == b.rows;
    }
};

pub const TerminalKey = union(enum) {
    bytes: []const u8,
    enter,
    escape,
    backspace,

    pub fn eql(a: TerminalKey, b: TerminalKey) bool {
        if (@as(std.meta.Tag(TerminalKey), a) != @as(std.meta.Tag(TerminalKey), b)) return false;
        return switch (a) {
            .bytes => |ba| std.mem.eql(u8, ba, b.bytes),
            .enter, .escape, .backspace => true,
        };
    }
};

test "PtySize validates bounds and TerminalRole parses strings" {
    try std.testing.expect(PtySize.default.isValid());
    try std.testing.expect((PtySize{ .cols = 1000, .rows = 262 }).isValid());
    try std.testing.expect(!(PtySize{ .cols = 0, .rows = 24 }).isValid());
    try std.testing.expect(!(PtySize{ .cols = 1000, .rows = 263 }).isValid());
    try std.testing.expect(!(PtySize{ .cols = 1001, .rows = 10 }).isValid());

    try std.testing.expectEqual(@as(?TerminalRole, .controller), TerminalRole.fromStr("controller"));
    try std.testing.expectEqual(@as(?TerminalRole, .observer), TerminalRole.fromStr("observer"));
    try std.testing.expectEqual(@as(?TerminalRole, null), TerminalRole.fromStr("admin"));
}
