//! Page complete text lines without materializing the file. Only recognized
//! image containers need a full, bounded read on the same open handle.
const std = @import("std");
const env = @import("../env.zig");
const Io = std.Io;
const Allocator = std.mem.Allocator;
const Image = @import("../env/image.zig").Image;

pub const Page = struct {
    text: []const u8,
    next: ?u64 = null,
    omitted: ?usize = null,
};
pub const Data = union(enum) { page: Page, image: Image };

fn imagePrefix(bytes: []const u8) bool {
    for ([_][]const u8{ "\x89PNG\r\n\x1a\n", "GIF89a", "GIF87a", "\xff\xd8\xff" }) |magic| if (std.mem.startsWith(u8, bytes, magic)) return true;
    if (bytes.len >= 12 and std.mem.startsWith(u8, bytes, "RIFF") and std.mem.eql(u8, bytes[8..12], "WEBP")) return true;
    return bytes.len >= 10 and std.mem.startsWith(u8, bytes, "BM") and std.mem.eql(u8, bytes[6..10], "\x00\x00\x00\x00");
}

fn image(file: env.FileReader, io: Io, a: Allocator, first: []const u8) !Data {
    var data: std.ArrayList(u8) = .empty;
    try data.appendSlice(a, first);
    var buf: [16384]u8 = undefined;
    while (true) {
        const n = try file.read(io, data.items.len, &buf);
        if (n > Image.max_source_bytes - data.items.len) return error.ImageTooLarge;
        try data.appendSlice(a, buf[0..n]);
        if (n < buf.len) break;
    }
    const source = (try Image.inspectSource(data.items)) orelse return error.InvalidImage;
    var scratch: []const u8 = &.{};
    return .{ .image = try source.fit(a, &scratch) };
}

pub fn run(e: env.ExecutionEnv, io: Io, a: Allocator, path: []const u8, offset: ?u32, limit: ?u16) !Data {
    const file = try e.fs.openFile(io, a, path);
    defer file.close(io);
    const begin = offset orelse 1;
    const lines = limit orelse 2000;
    const preview = try a.alloc(u8, 50 * 1024);
    var buf: [16384]u8 = undefined;
    var pos: usize = 0;
    var line: u64 = 1;
    var complete: usize = 0;
    var current: usize = 0;
    var omitted: ?usize = null;
    var next: ?u64 = null;
    outer: while (true) {
        const n = try file.read(io, pos, &buf);
        if (n == 0) break;
        if (pos == 0 and imagePrefix(buf[0..n])) {
            if (offset != null or limit != null) return error.ImagePagination;
            return image(file, io, a, buf[0..n]);
        }
        pos += n;
        if (pos > 64 * 1024 * 1024) return error.ScanLimit;
        var at: usize = 0;
        while (at < n) {
            if (line >= @as(u64, begin) + lines or omitted != null) {
                next = line;
                break :outer;
            }
            const end = if (std.mem.findScalarPos(u8, buf[0..n], at, '\n')) |nl| nl + 1 else n;
            const chunk = buf[at..end];
            at = end;
            const newline = chunk[chunk.len - 1] == '\n';
            if (line >= begin) {
                if (std.mem.findScalar(u8, chunk, 0) != null) return error.BinaryFile;
                if (current + chunk.len <= preview.len - complete) @memcpy(preview[complete + current ..][0..chunk.len], chunk) else if (complete != 0) {
                    next = line;
                    break :outer;
                }
                current += chunk.len;
                if (newline) {
                    if (current > preview.len) omitted = current else complete += current;
                    current = 0;
                }
            }
            if (newline) line += 1;
        }
        if (n < buf.len) break;
    }
    if (next == null) {
        if (current > preview.len) omitted = current else complete += current;
    }
    const text = preview[0..complete];
    if (!std.unicode.utf8ValidateSlice(text)) return error.BinaryFile;
    return .{ .page = .{ .text = text, .next = next, .omitted = omitted } };
}
