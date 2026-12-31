//! Split a bounded preview from the immutable bytes delivered to the host.
const std = @import("std");
const msg = @import("../message.zig");
const cm = @import("../codemode.zig");
const Attachment = @import("../storage.zig").Attachment;
const Image = @import("../env/image.zig").Image;
const Allocator = std.mem.Allocator;
const Text = []const u8;
const Content = std.ArrayList(msg.Content);
const Files = std.ArrayList(Attachment);

fn inlineImage(gpa: Allocator, a: Allocator, files: Allocator, list: *Files, left: *usize, mime: Text, data: Text) !msg.Image {
    const decoder = std.base64.standard.Decoder;
    const size = try decoder.calcSizeForSlice(data);
    if (size > Image.max_source_bytes) return error.ImageTooLarge;
    const raw = try gpa.alloc(u8, size);
    defer gpa.free(raw);
    try decoder.decode(raw, data);
    const source = try Image.inspectSource(raw) orelse return error.InvalidImage;
    if (!std.mem.eql(u8, source.format.mimeType(), mime)) return error.InvalidImage;
    var scratch: Text = &.{};
    defer gpa.free(scratch);
    const fitted = try source.fit(gpa, &scratch);
    var file = Attachment.init(.image, fitted.data);
    for (list.items) |existing| {
        if (existing.kind == .image and std.meta.eql(existing.digest, file.digest)) break;
    } else {
        if (file.bytes.len > left.*) return error.ImageTooLarge;
        left.* -= file.bytes.len;
        file.bytes = try files.dupe(u8, file.bytes);
        try list.append(a, file);
    }
    return .{ .blob = try a.dupe(u8, &std.fmt.bytesToHex(file.digest, .lower)), .mime_type = fitted.format.mimeType(), .width = fitted.width, .height = fitted.height };
}

fn prefix(bytes: Text, limit: usize) usize {
    var i: usize = 0;
    var lines: usize = 0;
    while (i < @min(bytes.len, limit)) : (i += 1) {
        if (bytes[i] == '\n') {
            lines += 1;
            if (lines >= 999) break;
        }
    }
    while (i > 0 and i < bytes.len and bytes[i] & 0xc0 == 0x80) i -= 1;
    return i;
}

fn suffix(bytes: Text, limit: usize) usize {
    var i = bytes.len;
    var lines: usize = 0;
    while (i > bytes.len -| limit) {
        if (bytes[i - 1] == '\n') {
            lines += 1;
            if (lines >= 999) break;
        }
        i -= 1;
    }
    while (i < bytes.len and bytes[i] & 0xc0 == 0x80) i += 1;
    return i;
}

pub const Projection = struct {
    content: []const msg.Content,
    attachments: []const Attachment,
    details: ?std.json.Value = null,
    failure: ?Text = null,
};

fn push(a: Allocator, items: *Content, text: Text) !void {
    if (text.len != 0) try items.append(a, .{ .text = .{ .text = try a.dupe(u8, text) } });
}

pub fn project(th: anytype, a: Allocator, script: cm.Script, out: cm.Result) !Projection {
    const files = th.runtime.attachment_arena.allocator();
    var list: Files = .empty;
    var content: Content = .empty;
    var joined: std.ArrayList(u8) = .empty;
    var ord: usize = 0;
    for (out.content) |block| if (block.text) |text| {
        if (ord != 0) try joined.append(files, '\n');
        try joined.appendSlice(files, text);
        ord += 1;
    };
    const raw = joined.items;
    var head = raw.len;
    var tail = raw.len;
    var marker: ?Text = null;
    var details: ?std.json.Value = null;
    const cap = 50 * 1024;
    if (raw.len > cap or std.mem.countScalar(u8, raw, '\n') >= 2000) {
        var file = Attachment.init(.output, raw);
        const hex = std.fmt.bytesToHex(file.digest, .lower);
        if (th.settings.output_directory) |dir| file.path = try std.fs.path.join(a, &.{ dir, &hex });
        try list.append(a, file);
        marker = try @import("../storage/outputs.zig").marker(a, file.path, "No file path available.");
        const half = (cap - marker.?.len) / 2;
        head = prefix(raw, half);
        tail = suffix(raw, half);
        const json = try std.json.Stringify.valueAlloc(a, .{ .truncated = true, .fullOutputPath = file.path, .blob = &hex, .size = raw.len }, .{ .emit_null_optional_fields = false });
        details = try std.json.parseFromSliceLeaky(std.json.Value, a, json, .{});
    }
    var left: usize = 16 * 1024 * 1024 - (if (list.items.len != 0) raw.len else 0);
    var offset: usize = 0;
    var failure = out.failure;
    for (out.content) |block| {
        if (block.image) |index| {
            for (script.deliveries) |d| {
                if (d.call.index == index and d.image != null) {
                    try content.append(a, .{ .image = d.image.? });
                    break;
                }
            } else return error.InvalidOutput;
        } else if (block.data) |data| {
            const img = inlineImage(th.gpa, a, files, &list, &left, block.mime orelse return error.InvalidImage, data) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => {
                    failure = "Invalid inline image.";
                    break;
                },
            };
            try content.append(a, .{ .image = img });
        } else if (block.text) |text| {
            const end = offset + text.len;
            if (offset < head) try push(a, &content, text[0..@min(text.len, head - offset)]);
            if (marker != null and end >= head) {
                try details.?.object.put(a, "markerIndex", .{ .integer = @intCast(content.items.len) });
                try push(a, &content, marker.?);
                marker = null;
            }
            if (end > tail) try push(a, &content, text[tail -| offset..]);
            offset = end + 1;
        } else return error.InvalidOutput;
    }
    return .{ .content = content.items, .attachments = list.items, .details = details, .failure = failure };
}
