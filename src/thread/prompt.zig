//! Prompt equality includes block boundaries and attachment references.
const std = @import("std");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const Allocator = std.mem.Allocator;

pub const Prompt = struct {
    timestamp: u64,
    request_id: ?ids.RequestId = null,
    content: []const msg.Content,
};

pub fn sameContent(left: []const msg.Content, right: []const msg.Content) bool {
    if (left.len != right.len) return false;
    for (left, right) |a, b| switch (a) {
        .text => |t| if (b != .text or !std.mem.eql(u8, t.text, b.text.text)) return false,
        .image => |img| if (b != .image or img.width != b.image.width or img.height != b.image.height or
            !std.mem.eql(u8, img.blob, b.image.blob) or !std.mem.eql(u8, img.mime_type, b.image.mime_type)) return false,
    };
    return true;
}

pub fn copyContent(a: Allocator, content: []const msg.Content) ![]const msg.Content {
    const result = try a.alloc(msg.Content, content.len);
    var remaining: usize = 1024 * 1024;
    var nonempty = false;
    for (content, result) |item, *dest| switch (item) {
        .text => |t| {
            if (t.text.len > remaining) return error.InputTooLarge;
            if (!std.unicode.utf8ValidateSlice(t.text)) return error.InvalidInput;
            remaining -= t.text.len;
            nonempty = nonempty or t.text.len != 0;
            dest.* = .{ .text = .{ .text = try a.dupe(u8, t.text) } };
        },
        .image => |img| {
            if (img.blob.len > remaining or img.mime_type.len > remaining - img.blob.len) return error.InputTooLarge;
            if (img.width == 0 or img.height == 0 or img.blob.len == 0 or !std.unicode.utf8ValidateSlice(img.blob) or
                !std.unicode.utf8ValidateSlice(img.mime_type) or !std.mem.startsWith(u8, img.mime_type, "image/")) return error.InvalidInput;
            remaining -= img.blob.len + img.mime_type.len;
            nonempty = true;
            dest.* = .{ .image = .{
                .width = img.width,
                .height = img.height,
                .blob = try a.dupe(u8, img.blob),
                .mime_type = try a.dupe(u8, img.mime_type),
            } };
        },
    };
    if (!nonempty) return error.InvalidInput;
    return result;
}
