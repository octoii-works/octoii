//! Only inspect the primary TIFF directory. Thumbnail orientation, GPS and
//! unrelated metadata never influence the preview.
const std = @import("std");
const mem = std.mem;

const prefix = "Exif\x00\x00";

fn directory(bytes: []const u8, comptime endian: std.lang.Endian) ?u8 {
    if (bytes.len < 8 or mem.readInt(u16, bytes[2..4], endian) != 42) return null;
    const offset = mem.readInt(u32, bytes[4..8], endian);
    if (offset < 8 or offset > bytes.len - 2) return null;
    const ifd = bytes[offset..];
    const count = mem.readInt(u16, ifd[0..2], endian);
    if (count > (ifd.len - 2) / 12) return null;
    for (0..count) |i| {
        const entry = ifd[2 + 12 * i ..][0..12];
        if (mem.readInt(u16, entry[0..2], endian) != 0x0112) continue;
        if (mem.readInt(u16, entry[2..4], endian) != 3 or
            mem.readInt(u32, entry[4..8], endian) != 1) return null;
        const value = mem.readInt(u16, entry[8..10], endian);
        return if (value >= 1 and value <= 8) @intCast(value) else null;
    }
    return null;
}

fn tiff(payload: []const u8) ?u8 {
    const bytes = if (mem.startsWith(u8, payload, prefix)) payload[prefix.len..] else payload;
    if (mem.startsWith(u8, bytes, "II")) return directory(bytes, .little);
    if (mem.startsWith(u8, bytes, "MM")) return directory(bytes, .big);
    return null;
}

fn jpeg(data: []const u8) ?u8 {
    var rest = data;
    while (rest.len >= 4 and rest[0] == 0xff) {
        rest = mem.trimStart(u8, rest, "\xff");
        if (rest.len < 3 or rest[0] == 0xda or rest[0] == 0xd9) break;
        const length = mem.readInt(u16, rest[1..3], .big);
        if (length < 2 or length >= rest.len) break;
        const payload = rest[3..][0 .. length - 2];
        if (rest[0] == 0xe1 and mem.startsWith(u8, payload, prefix)) {
            if (tiff(payload)) |value| return value;
        }
        rest = rest[1 + @as(usize, length) ..];
    }
    return null;
}

fn chunks(data: []const u8, comptime png: bool) ?u8 {
    var rest = data;
    while (rest.len >= 8) {
        const length = if (png) mem.readInt(u32, rest[0..4], .big) else mem.readInt(u32, rest[4..8], .little);
        const trailer: usize = if (png) 4 else length & 1;
        if (length > rest.len - 8 or trailer > rest.len - 8 - length) break;
        const payload = rest[8..][0..length];
        if (png) {
            if (mem.eql(u8, rest[4..8], "IEND")) break;
            if (mem.eql(u8, rest[4..8], "eXIf")) {
                const crc = std.hash.Crc32.hash(rest[4..][0 .. 4 + length]);
                if (crc == mem.readInt(u32, rest[8..][length..][0..4], .big)) return tiff(payload);
            }
        } else if (mem.eql(u8, rest[0..4], "EXIF")) return tiff(payload);
        rest = rest[8..][length..][trailer..];
    }
    return null;
}

/// Unknown or malformed metadata falls back to the original pixel order.
pub fn orientation(data: []const u8) u8 {
    if (mem.startsWith(u8, data, "\xff\xd8")) return jpeg(data[2..]) orelse 1;
    if (mem.startsWith(u8, data, "\x89PNG\r\n\x1a\n")) return chunks(data[8..], true) orelse 1;
    if (data.len >= 12 and mem.eql(u8, data[0..4], "RIFF") and mem.eql(u8, data[8..12], "WEBP"))
        return chunks(data[12..], false) orelse 1;
    return 1;
}

const testing = std.testing;
const little = "II\x2a\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00";
const big = "MM\x00\x2a\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x08\x00\x00\x00\x00\x00\x00";

test "primary TIFF orientation supports either byte order and rejects malformed tags" {
    try testing.expectEqual(6, tiff(little).?);
    try testing.expectEqual(8, tiff(big).?);
    for (0..22) |n| try testing.expect(tiff(little[0..n]) == null);
    for ([_]usize{ 2, 4, 8, 10, 12, 14, 18 }) |i| {
        var damaged = little.*;
        damaged[i] = 0xff;
        try testing.expect(tiff(&damaged) == null);
    }
}

test "WebP chunk padding, PNG CRC, and JPEG scan boundaries" {
    const webp = "RIFF\x30\x00\x00\x00WEBPJUNK\x01\x00\x00\x00x\x00EXIF\x1a\x00\x00\x00" ++ big;
    try testing.expectEqual(8, orientation(webp));
    var png = ("\x89PNG\r\n\x1a\n\x00\x00\x00\x1aeXIf" ++ little ++ "\x00\x00\x00\x00").*;
    try testing.expectEqual(1, orientation(&png));
    mem.writeInt(u32, png[42..46], std.hash.Crc32.hash(png[12..42]), .big);
    try testing.expectEqual(6, orientation(&png));
    const app = "\xff\xe1\x00\x22" ++ prefix ++ little;
    try testing.expectEqual(1, orientation("\xff\xd8\xff\xda\x00\x02" ++ app));
    try testing.expectEqual(6, orientation("\xff\xd8\xff\xe1\x00\x05xmp" ++ app));
}

test "all eight EXIF mappings preserve RGBA channels on a non-square raster" {
    const codec = @import("image_c");
    const pixels = [_]u32{ 1, 2, 3, 4, 5, 6 };
    const expected = [_][6]u32{
        .{ 1, 2, 3, 4, 5, 6 }, .{ 3, 2, 1, 6, 5, 4 }, .{ 6, 5, 4, 3, 2, 1 }, .{ 4, 5, 6, 1, 2, 3 },
        .{ 1, 4, 2, 5, 3, 6 }, .{ 4, 1, 5, 2, 6, 3 }, .{ 6, 3, 5, 2, 4, 1 }, .{ 3, 6, 2, 5, 1, 4 },
    };
    for (expected, 1..) |want, tag| {
        var actual: [6]u32 = @splat(0);
        codec.octoii_orient_rgba(mem.asBytes(&pixels), mem.asBytes(&actual), 3, 2, @intCast(tag));
        try testing.expectEqualSlices(u32, &want, &actual);
    }
}

test "fuzz EXIF offsets, marker lengths and chunk boundaries" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var bytes: [512]u8 = undefined;
            const data = bytes[0..smith.slice(&bytes)];
            _ = tiff(data);
            _ = jpeg(data);
            _ = chunks(data, true);
            _ = chunks(data, false);
        }
    }.check, .{});
}

test "read applies orientation once, with and without downscaling" {
    const memory = @import("memory.zig");
    const gpa = testing.allocator;
    var ws: memory.Workspace = .{};
    defer ws.deinit(gpa);
    const original = @embedFile("codec/fixtures/red.jpg");
    const input = original[0..2] ++ "\xff\xe1\x00\x22" ++ prefix ++ little ++ original[2..];
    try ws.put(gpa, "camera.jpg", input);
    const read = @import("thread.zig").Action{ .read = .{ .path = "camera.jpg" } };
    const result = try memory.execute(gpa, &ws, read);
    const image = result.image.?;
    try testing.expectEqual(49, image.width);
    try testing.expectEqual(1568, image.height);
    try testing.expectEqual(1, orientation(image.data));
    try testing.expectEqualSlices(u8, input, (try ws.read("camera.jpg")).text);

    // Insert a second orientation in the new PNG, now within both size limits.
    var chunk = ("\x00\x00\x00\x1aeXIf" ++ big ++ "\x00\x00\x00\x00").*;
    mem.writeInt(u32, chunk[34..38], std.hash.Crc32.hash(chunk[4..34]), .big);
    const upright = try mem.concat(gpa, u8, &.{ image.data[0..33], &chunk, image.data[33..] });
    defer gpa.free(upright);
    try ws.put(gpa, "camera.jpg", upright);
    const restored = (try memory.execute(gpa, &ws, read)).image.?;
    try testing.expectEqual(1568, restored.width);
    try testing.expectEqual(49, restored.height);
    try testing.expectEqual(1, orientation(restored.data));
    try testing.expectEqualSlices(u8, upright, (try ws.read("camera.jpg")).text);
}
