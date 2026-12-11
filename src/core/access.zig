//! Monotonic process/session access ceiling (`read_only < ask < auto < full`).

const std = @import("std");

/// Monotonic access ceiling for filesystem mounts and capability attenuation.
pub const AccessMode = enum(u8) {
    read_only = 0,
    ask = 1,
    auto = 2,
    full = 3,

    pub const default: AccessMode = .auto;

    pub fn asStr(self: AccessMode) []const u8 {
        return switch (self) {
            .read_only => "read_only",
            .ask => "ask",
            .auto => "auto",
            .full => "full",
        };
    }

    pub fn fromStr(s: []const u8) ?AccessMode {
        if (std.mem.eql(u8, s, "read_only")) return .read_only;
        if (std.mem.eql(u8, s, "ask")) return .ask;
        if (std.mem.eql(u8, s, "auto")) return .auto;
        if (std.mem.eql(u8, s, "full")) return .full;
        return null;
    }

    pub fn isAtMost(self: AccessMode, ceiling: AccessMode) bool {
        return @backingInt(self) <= @backingInt(ceiling);
    }

    pub fn min(a: AccessMode, b: AccessMode) AccessMode {
        return if (@backingInt(a) <= @backingInt(b)) a else b;
    }

    pub fn allowsWrite(self: AccessMode) bool {
        return self != .read_only;
    }

    pub fn format(self: AccessMode, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll(self.asStr());
    }
};

test "AccessMode preserves strict monotonic lattice read_only < ask < auto < full" {
    try std.testing.expect(AccessMode.read_only.isAtMost(.ask));
    try std.testing.expect(AccessMode.ask.isAtMost(.auto));
    try std.testing.expect(AccessMode.auto.isAtMost(.full));
    try std.testing.expect(!AccessMode.full.isAtMost(.auto));
    try std.testing.expect(!AccessMode.auto.isAtMost(.ask));
    try std.testing.expect(!AccessMode.ask.isAtMost(.read_only));
    try std.testing.expectEqual(AccessMode.ask, AccessMode.min(.auto, .ask));
    try std.testing.expect(!AccessMode.read_only.allowsWrite());
    try std.testing.expect(AccessMode.auto.allowsWrite());

    for ([_]AccessMode{ .read_only, .ask, .auto, .full }) |m| {
        try std.testing.expectEqual(@as(?AccessMode, m), AccessMode.fromStr(m.asStr()));
    }
}
