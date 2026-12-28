//! Resolve immutable content references at the transport boundary.
const std = @import("std");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const Allocator = std.mem.Allocator;

pub const Resolver = struct {
    context: *anyopaque,
    load: *const fn (*anyopaque, []const u8) anyerror![]const u8,
};

pub fn contains(blocks: []const msg.Content) bool {
    for (blocks) |block| if (block == .image) return true;
    return false;
}

pub const Projection = struct {
    source: ?Resolver,
    bytes: usize = 0,
    tokens: usize = 0,

    pub fn write(self: *Projection, a: Allocator, out: *std.json.Stringify, protocol: model.Protocol, blocks: []const msg.Content) !void {
        const source = self.source orelse return error.ImageUnavailable;
        for (blocks) |block| switch (block) {
            .text => |text| try out.write(.{ .type = if (protocol == .responses) @as([]const u8, "input_text") else "text", .text = text.text }),
            .image => |image| {
                if (image.blob.len != 64) return error.InvalidDigest;
                for (image.blob) |c| if (!std.ascii.isHex(c) or std.ascii.isUpper(c)) return error.InvalidDigest;
                const raw = try source.load(source.context, image.blob);
                const info = (try @import("../env/image.zig").Image.inspect(raw)) orelse return error.InvalidImage;
                var hash: [32]u8 = undefined;
                std.crypto.hash.Blake3.hash(raw, &hash, .{});
                if (!std.mem.eql(u8, &std.fmt.bytesToHex(hash, .lower), image.blob) or
                    !std.mem.eql(u8, image.mime_type, info.format.mimeType()) or info.width != image.width or info.height != image.height) return error.InvalidImage;
                const base64 = std.base64.standard.Encoder;
                const n = base64.calcSize(raw.len);
                if (n > 12 * 1024 * 1024 - self.bytes) return error.RequestTooLarge;
                self.bytes += n;
                self.tokens += 85 + 170 * ((info.width + 511) / 512) * ((info.height + 511) / 512);
                const encoded = base64.encode(try a.alloc(u8, n), raw);
                if (protocol == .messages) {
                    try out.write(.{ .type = "image", .source = .{ .type = "base64", .media_type = image.mime_type, .data = encoded } });
                } else {
                    const url = try std.mem.concat(a, u8, &.{ "data:", image.mime_type, ";base64,", encoded });
                    if (protocol == .responses) try out.write(.{ .type = "input_image", .image_url = url }) else try out.write(.{ .type = "image_url", .image_url = .{ .url = url } });
                }
            },
        };
    }
};
