//! Model identity and the usage reported with a single response.
const std = @import("std");

pub const ModelRef = struct {
    provider: []const u8,
    id: []const u8,

    pub fn parse(text: []const u8) error{InvalidModelRef}!ModelRef {
        const slash = std.mem.findScalar(u8, text, '/') orelse return error.InvalidModelRef;
        if (slash == 0 or slash + 1 == text.len) return error.InvalidModelRef;
        return .{ .provider = text[0..slash], .id = text[slash + 1 ..] };
    }

    pub fn jsonStringify(self: ModelRef, out: *std.json.Stringify) std.json.Stringify.Error!void {
        try out.beginWriteRaw();
        try out.writer.writeByte('"');
        try std.json.Stringify.encodeJsonStringChars(self.provider, out.options, out.writer);
        try out.writer.writeByte('/');
        try std.json.Stringify.encodeJsonStringChars(self.id, out.options, out.writer);
        try out.writer.writeByte('"');
        out.endWriteRaw();
    }
};

pub const Usage = struct {
    input: ?u64 = null,
    output: ?u64 = null,
    cache_read: ?u64 = null,
    cache_write: ?u64 = null,
    reasoning: ?u64 = null,
    total: ?u64 = null,
    cost: ?Cost = null,
};

pub const Cost = struct {
    source: enum { provider, estimated },
    input: ?f64 = null,
    output: ?f64 = null,
    cache_read: ?f64 = null,
    cache_write: ?f64 = null,
    total: ?f64 = null,
};
