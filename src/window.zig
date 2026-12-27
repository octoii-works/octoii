//! Map the dense resident window to the original one-based message positions.
//! A cut retains at most two earlier pins followed by the uncovered suffix.
const std = @import("std");

pub const Map = struct {
    boundary: usize = 0,
    cut: usize = 0,
    pins: [2]usize = .{ 0, 0 },
    count: usize = 0,

    pub fn init(boundary: usize, cut: usize, pins: []const usize, len: usize) !Map {
        if (pins.len > 2 or pins.len > len) return error.InvalidWindow;
        var result = Map{ .boundary = boundary, .cut = cut, .count = pins.len };
        var previous: usize = 0;
        for (pins, 0..) |pin, i| {
            if (pin <= previous or pin > cut) return error.InvalidWindow;
            result.pins[i] = pin;
            previous = pin;
        }
        try result.validate(len);
        return result;
    }

    pub fn validate(self: Map, len: usize) !void {
        if (len < self.count or self.cut > 262143 or len - self.count > 262143 - self.cut or self.boundary > std.math.maxInt(usize) - 262143)
            return error.InvalidWindow;
    }

    pub fn absolute(self: Map, pos: usize) usize {
        if (pos == 0) return 0;
        if (pos <= self.count) return self.pins[pos - 1];
        return self.cut + (pos - self.count);
    }

    pub fn local(self: Map, pos: usize) error{NotFound}!usize {
        if (pos == 0) return 0;
        if (pos > self.cut) return self.count + (pos - self.cut);
        for (self.pins[0..self.count], 1..) |pin, i| if (pin == pos) return i;
        return error.NotFound;
    }

    // A boundary includes omitted positions even with zero pinned messages.
    pub fn end(self: Map, len: usize) usize {
        return self.cut + (len - self.count);
    }

    pub fn localEnd(self: Map, pos: usize) !usize {
        if (pos < self.cut or pos > 262143) return error.InvalidWindow;
        return self.count + (pos - self.cut);
    }

    pub fn id(self: Map, pos: usize) usize {
        return self.boundary + self.absolute(pos);
    }

    pub fn upper(self: Map, len: usize) usize {
        return self.boundary + self.end(len);
    }

    pub fn position(self: Map, seq: usize, len: usize) !usize {
        if (seq <= self.boundary or seq > self.upper(len)) return error.NotFound;
        return self.local(seq - self.boundary);
    }
};

test "window references retain gaps and boundaries across zero, one or two pins" {
    const t = std.testing;
    for (0..3) |n| {
        const pins = [_]usize{ 2, 8 };
        const w = try Map.init(3, 10, pins[0..n], n + 4);
        try t.expectEqual(13, w.upper(n));
        try t.expectEqual(14, w.id(n + 1));
        try t.expectError(error.NotFound, w.position(13, n + 4));
        for (1..n + 5) |i| try t.expectEqual(i, try w.position(w.id(i), n + 4));
    }
    try t.expectError(error.InvalidWindow, Map.init(0, 5, &.{ 3, 3 }, 2));
}
