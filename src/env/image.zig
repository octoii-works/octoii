//! Inspect encoded images and fit oversized attachments without modifying the source.
const std = @import("std");
const mem = std.mem;

pub const Format = enum {
    png,
    jpeg,
    gif,
    webp,
    bmp,

    pub fn mimeType(self: Format) []const u8 {
        return switch (self) {
            inline else => |tag| "image/" ++ @tagName(tag),
        };
    }
};

pub const Image = struct {
    format: Format,
    width: u32,
    height: u32,
    data: []const u8,

    // Leave room for base64 expansion under a 5 MiB encoded payload limit.
    pub const max_bytes = 5 * 1024 * 1024 / 4 * 3;
    pub const max_source_bytes = 20 * 1024 * 1024;
    pub const max_edge = 1568;
    pub const max_pixels = 32 * 1024 * 1024;

    fn init(format: Format, data: []const u8, width: u32, height: u32) !Image {
        if (width == 0 or height == 0) return error.InvalidImage;
        if (@as(u64, width) * height > max_pixels) return error.ImageTooLarge;
        return .{ .format = format, .width = width, .height = height, .data = data };
    }

    /// Null means no recognized signature. These are container and dimension
    /// checks, not a full validation of compressed pixel data.
    pub fn inspect(data: []const u8) !?Image {
        if (data.len > max_bytes) return error.ImageTooLarge;
        return inspectSource(data);
    }

    /// Source limits are distinct from the encoded provider budget.
    pub fn inspectSource(data: []const u8) !?Image {
        const format: Format = if (mem.startsWith(u8, data, "\x89PNG\r\n\x1a\n"))
            .png
        else if (mem.startsWith(u8, data, "\xff\xd8\xff"))
            .jpeg
        else if (mem.startsWith(u8, data, "GIF87a") or mem.startsWith(u8, data, "GIF89a"))
            .gif
        else if (data.len >= 12 and mem.eql(u8, data[0..4], "RIFF") and mem.eql(u8, data[8..12], "WEBP"))
            .webp
        else if (data.len >= 14 and mem.eql(u8, data[0..2], "BM") and mem.eql(u8, data[6..10], "\x00\x00\x00\x00"))
            .bmp
        else
            return null;
        if (data.len > max_source_bytes) return error.ImageTooLarge;
        return switch (format) {
            .png => blk: {
                if (data.len < 57 or !mem.eql(u8, data[8..16], "\x00\x00\x00\x0dIHDR") or
                    !mem.endsWith(u8, data, "\x00\x00\x00\x00IEND\xae\x42\x60\x82")) return error.InvalidImage;
                break :blk try init(format, data, mem.readInt(u32, data[16..20], .big), mem.readInt(u32, data[20..24], .big));
            },
            .gif => blk: {
                if (data.len < 24 or data[data.len - 1] != 0x3b or mem.findScalar(u8, data[13..], 0x2c) == null) return error.InvalidImage;
                break :blk try init(format, data, mem.readInt(u16, data[6..8], .little), mem.readInt(u16, data[8..10], .little));
            },
            .jpeg => try jpeg(data),
            .webp => try webp(data),
            .bmp => blk: {
                if (data.len < 54 or mem.readInt(u32, data[2..6], .little) != data.len or
                    mem.readInt(u32, data[14..18], .little) < 40 or mem.readInt(u32, data[10..14], .little) >= data.len) return error.InvalidImage;
                const w = mem.readInt(i32, data[18..22], .little);
                if (w <= 0) return error.InvalidImage;
                break :blk try init(format, data, @intCast(w), @abs(mem.readInt(i32, data[22..26], .little)));
            },
        };
    }

    /// Small upright attachments borrow the input. Converted PNGs borrow scratch.
    pub fn fit(self: Image, gpa: mem.Allocator, scratch: *[]const u8) !Image {
        if (self.data.len > max_source_bytes) return error.ImageTooLarge;
        const orientation = @import("exif.zig").orientation(self.data);
        if (orientation == 1 and @max(self.width, self.height) <= max_edge and self.data.len <= max_bytes) return self;
        if (@max(self.width, self.height) > 32768 or
            @as(u64, self.width) * self.height > max_pixels) return error.ImageTooLarge;
        const codec = @import("image_c");
        var len: usize = 0;
        const png = codec.octoii_fit_png(self.data.ptr, self.data.len, @intFromBool(self.format == .webp), @intCast(self.width), @intCast(self.height), max_edge, orientation, max_bytes, &len) orelse return error.ImageResizeFailed;
        defer codec.octoii_free_png(png);
        if (len == 0 or len > max_bytes) return error.ImageResizeFailed;
        var result = try inspect(png[0..len]) orelse return error.ImageResizeFailed;
        result.data = try gpa.dupe(u8, result.data);
        gpa.free(scratch.*);
        scratch.* = result.data;
        return result;
    }

    fn jpeg(data: []const u8) !Image {
        if (!mem.endsWith(u8, data, "\xff\xd9")) return error.InvalidImage;
        var i: usize = 2;
        while (i < data.len and data[i] == 0xff) {
            while (i < data.len and data[i] == 0xff) i += 1;
            if (data.len - i < 3) break;
            const marker = data[i];
            i += 1;
            const len = mem.readInt(u16, data[i..][0..2], .big);
            if (len < 2 or len > data.len - i or marker == 0xda) break;
            switch (marker) {
                0xc0...0xc3, 0xc5...0xc7, 0xc9...0xcb, 0xcd...0xcf => {
                    if (len < 11 or mem.find(u8, data[i + len ..], "\xff\xda") == null) return error.InvalidImage;
                    return init(.jpeg, data, mem.readInt(u16, data[i + 5 ..][0..2], .big), mem.readInt(u16, data[i + 3 ..][0..2], .big));
                },
                else => i += len,
            }
        }
        return error.InvalidImage;
    }

    fn webp(data: []const u8) !Image {
        if (data.len < 25 or mem.readInt(u32, data[4..8], .little) != data.len - 8) return error.InvalidImage;
        const size = mem.readInt(u32, data[16..20], .little);
        if (size > data.len - 20) return error.InvalidImage;
        const tag = data[12..16];
        if (mem.eql(u8, tag, "VP8L") and size >= 5 and data[20] == 0x2f) {
            const packed_size = mem.readInt(u32, data[21..25], .little);
            return init(.webp, data, (packed_size & 0x3fff) + 1, ((packed_size >> 14) & 0x3fff) + 1);
        }
        if (size < 10) return error.InvalidImage;
        if (mem.eql(u8, tag, "VP8X") and data.len > 30) {
            return init(.webp, data, @as(u32, mem.readInt(u24, data[24..27], .little)) + 1, @as(u32, mem.readInt(u24, data[27..30], .little)) + 1);
        }
        if (mem.eql(u8, tag, "VP8 ") and mem.eql(u8, data[23..26], "\x9d\x01\x2a")) {
            return init(.webp, data, mem.readInt(u16, data[26..28], .little) & 0x3fff, mem.readInt(u16, data[28..30], .little) & 0x3fff);
        }
        return error.InvalidImage;
    }
};

const testing = std.testing;

test "PNG dimensions and byte bounds are checked before copying" {
    const b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    var bytes: [68]u8 = undefined;
    try std.base64.standard.Decoder.decode(&bytes, b64);
    const image = (try Image.inspect(&bytes)).?;
    try testing.expectEqualStrings("image/png", image.format.mimeType());
    try testing.expectEqual(1, image.width);
    try testing.expectEqual(1, image.height);
    for (8..bytes.len) |len| try testing.expectError(error.InvalidImage, Image.inspect(bytes[0..len]));
    @memset(bytes[16..24], 0xff);
    try testing.expectError(error.ImageTooLarge, Image.inspect(&bytes));
    const large = try testing.allocator.alloc(u8, Image.max_bytes + 1);
    defer testing.allocator.free(large);
    @memcpy(large[0..8], bytes[0..8]);
    try testing.expectError(error.ImageTooLarge, Image.inspect(large));
}

test "bounded JPEG segment walk and WebP and BMP header layouts" {
    const jpeg = "\xff\xd8\xff\xe0\x00\x04ab\xff\xc0\x00\x0b\x08\x00\x03\x00\x02\x01\x01\x11\x00\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\x00\xff\xd9";
    const webp = "RIFF\x16\x00\x00\x00WEBPVP8 \x0a\x00\x00\x00\x00\x00\x00\x9d\x01\x2a\x02\x00\x03\x00";
    var bmp: [60]u8 = @splat(0);
    @memcpy(bmp[0..2], "BM");
    bmp[2] = 60;
    bmp[10] = 54;
    bmp[14] = 40;
    bmp[18] = 2;
    mem.writeInt(i32, bmp[22..26], -3, .little);
    for ([_][]const u8{ jpeg, webp, &bmp }, [_]Format{ .jpeg, .webp, .bmp }) |bytes, format| {
        const image = (try Image.inspect(bytes)).?;
        try testing.expectEqual(format, image.format);
        try testing.expectEqual(2, image.width);
        try testing.expectEqual(3, image.height);
    }
    try testing.expectError(error.InvalidImage, Image.inspect("\xff\xd8\xff\xe0\xff\xff\xff\xd9"));
}

test "fuzz image container lengths and signatures" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var bytes: [512]u8 = undefined;
            const n = smith.slice(&bytes);
            for ([_][]const u8{ "\x89PNG\r\n\x1a\n", "GIF89a", "BM", "RIFF", "\xff\xd8\xff" }) |prefix| {
                if (n < prefix.len) continue;
                @memcpy(bytes[0..prefix.len], prefix);
                _ = Image.inspect(bytes[0..n]) catch continue;
            }
        }
    }.check, .{});
}
