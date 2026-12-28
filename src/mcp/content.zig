//! Project an MCP tools/call reply into one Code Mode delivery.
const std = @import("std");
const tools = @import("../tools.zig");
const Content = @import("../message.zig").Content;
const Image = @import("../env/image.zig").Image;
const Attachment = @import("../storage.zig").Attachment;
const A = std.mem.Allocator;
const V = std.json.Value;
const Text = []const u8;

fn string(block: V, key: Text) !Text {
    if (block != .object) return error.InvalidMcpContent;
    const value = block.object.get(key) orelse return error.InvalidMcpContent;
    return if (value == .string) value.string else error.InvalidMcpContent;
}

fn decodeImage(a: A, block: V) !Image {
    const mime = try string(block, "mimeType");
    const data = try string(block, "data");
    const decoder = std.base64.standard.Decoder;
    const size = decoder.calcSizeForSlice(data) catch return error.InvalidMcpContent;
    if (size == 0 or size > Image.max_source_bytes) return error.InvalidMcpContent;
    const raw = try a.alloc(u8, size);
    errdefer a.free(raw);
    decoder.decode(raw, data) catch return error.InvalidMcpContent;
    const source = (Image.inspectSource(raw) catch return error.InvalidMcpContent) orelse return error.InvalidMcpContent;
    if (!std.mem.eql(u8, mime, source.format.mimeType())) return error.InvalidMcpContent;

    // fit replaces and frees the source buffer only when conversion succeeds.
    var scratch: Text = raw;
    return source.fit(a, &scratch) catch |err| switch (err) {
        error.OutOfMemory => return err,
        else => return error.InvalidMcpContent,
    };
}

/// Text and structured values borrow the RPC result in the operation arena.
pub fn project(a: A, call: tools.Invocation, ts: u64, result: V) !tools.ToolResult {
    if (result != .object) return error.InvalidMcpContent;
    const blocks = result.object.get("content") orelse return error.InvalidMcpContent;
    if (blocks != .array or blocks.array.items.len > 128) return error.InvalidMcpContent;
    const is_error = result.object.get("isError") orelse V{ .bool = false };
    if (is_error != .bool) return error.InvalidMcpContent;
    const output = try a.alloc(Content, blocks.array.items.len);
    errdefer a.free(output);
    var reply: tools.ToolResult = .{
        .ticket = call.ticket,
        .timestamp = ts,
        .status = if (is_error.bool) .failed else .completed,
        .output = output,
        .structured_output = result.object.get("structuredContent"),
    };
    for (blocks.array.items, output) |block, *dest| {
        const kind = try string(block, "type");
        if (std.mem.eql(u8, kind, "text")) {
            dest.* = .{ .text = .{ .text = try string(block, "text") } };
            continue;
        }
        // Script delivery resolves to one opaque handle, with no companion value.
        if (!std.mem.eql(u8, kind, "image") or output.len != 1 or reply.structured_output != null)
            return error.UnsupportedMcpContent;
        const image = try decodeImage(a, block);
        errdefer a.free(image.data);
        const file = Attachment.init(.image, image.data);
        dest.* = .{ .image = .{
            .blob = try a.dupe(u8, &std.fmt.bytesToHex(file.digest, .lower)),
            .mime_type = image.format.mimeType(),
            .width = image.width,
            .height = image.height,
        } };
        reply.image_bytes = file.bytes;
    }
    return reply;
}

const t = std.testing;
const invocation: tools.Invocation = .{ .ticket = .{ .id = @fromBackingInt(7), .attempt = 2 }, .name = "sample.capture", .arguments = .null };
const png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const image_block = "{\"type\":\"image\",\"mimeType\":\"image/png\",\"data\":\"" ++ png ++ "\"}";
const text_block = "{\"type\":\"text\",\"text\":\"first\"}";

fn fixture(a: A, json: Text) !tools.ToolResult {
    return project(a, invocation, 42, try std.json.parseFromSliceLeaky(V, a, json, .{}));
}

test "MCP text blocks, structured values and tool errors retain their identity" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const reply = try fixture(a,
        \\{"content":[{"type":"text","text":"first"},{"type":"text","text":"second"}],"structuredContent":{"ok":false},"isError":true}
    );
    try t.expectEqual(invocation.ticket, reply.ticket);
    try t.expectEqual(42, reply.timestamp);
    try t.expectEqual(.failed, reply.status);
    try t.expectEqual(2, reply.output.len);
    try t.expectEqualStrings("first", reply.output[0].text.text);
    try t.expectEqualStrings("second", reply.output[1].text.text);
    try t.expect(!reply.structured_output.?.object.get("ok").?.bool);
    try t.expectEqual(null, reply.image_bytes);
    const empty = try fixture(a, "{\"content\":[],\"structuredContent\":null}");
    try t.expectEqual(.completed, empty.status);
    try t.expectEqual(0, empty.output.len);
    try t.expect(empty.structured_output.? == .null);
}

test "MCP image handle identifies the exact fitted attachment" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const small = try fixture(a, "{\"content\":[" ++ image_block ++ "]}");
    try t.expectEqual(.completed, small.status);
    try t.expectEqual(1, small.output.len);
    try t.expectEqual(1, small.output[0].image.width);
    var bytes: [68]u8 = undefined;
    try std.base64.standard.Decoder.decode(&bytes, png);
    try t.expectEqualSlices(u8, &bytes, small.image_bytes.?);

    const jpeg = @embedFile("../codec/fixtures/red.jpg");
    const encoder = std.base64.standard.Encoder;
    var buf: [encoder.calcSize(jpeg.len)]u8 = undefined;
    const result = try fixture(a, try std.mem.concat(a, u8, &.{
        "{\"content\":[{\"type\":\"image\",\"mimeType\":\"image/jpeg\",\"data\":\"",
        encoder.encode(&buf, jpeg),
        "\"}]}",
    }));
    const image = result.output[0].image;
    try t.expectEqualStrings("image/png", image.mime_type);
    try t.expectEqual(Image.max_edge, image.width);
    try t.expectEqual(49, image.height);
    try t.expectEqual(.png, (try Image.inspect(result.image_bytes.?)).?.format);
    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(result.image_bytes.?, &digest, .{});
    try t.expectEqualStrings(&std.fmt.bytesToHex(digest, .lower), image.blob);
}

test "MCP rejects content that cannot be delivered as one script value" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for ([_]Text{
        "{\"content\":[" ++ text_block ++ "," ++ image_block ++ "]}",
        "{\"content\":[" ++ image_block ++ "," ++ text_block ++ "]}",
        "{\"content\":[" ++ image_block ++ "," ++ image_block ++ "]}",
        "{\"content\":[" ++ image_block ++ "],\"structuredContent\":{}}",
        "{\"content\":[{\"type\":\"audio\"}]}",
    }) |json| try t.expectError(error.UnsupportedMcpContent, fixture(arena.allocator(), json));
}

test "MCP rejects malformed tool replies, base64, image containers and MIME mismatches" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for ([_]Text{
        "null",
        "{}",
        "{\"content\":false}",
        "{\"content\":[],\"isError\":1}",
        "{\"content\":[null]}",
        "{\"content\":[{\"type\":\"text\",\"text\":null}]}",
        "{\"content\":[{\"type\":\"image\",\"data\":\"" ++ png ++ "\"}]}",
        "{\"content\":[{\"type\":\"image\",\"mimeType\":\"image/jpeg\",\"data\":\"" ++ png ++ "\"}]}",
        "{\"content\":[{\"type\":\"image\",\"mimeType\":\"image/png\",\"data\":\"!!!!\"}]}",
        "{\"content\":[{\"type\":\"image\",\"mimeType\":\"image/png\",\"data\":\"YWJj\"}]}",
    }) |json| try t.expectError(error.InvalidMcpContent, fixture(arena.allocator(), json));
    const a = arena.allocator();
    const blocks: [129]Text = @splat(text_block);
    const many = try std.mem.join(a, ",", &blocks);
    try t.expectError(error.InvalidMcpContent, fixture(a, try std.mem.concat(a, u8, &.{ "{\"content\":[", many, "]}" })));
}

test "fuzz MCP base64 image data" {
    try t.fuzz({}, struct {
        fn check(_: void, smith: *t.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(t.allocator);
            defer arena.deinit();
            const a = arena.allocator();
            var buf: [512]u8 = undefined;
            const block = try std.json.parseFromSliceLeaky(V, a, image_block, .{});
            block.object.getPtr("data").?.* = .{ .string = buf[0..smith.slice(&buf)] };
            _ = decodeImage(a, block) catch |err| switch (err) {
                error.InvalidMcpContent => return,
                else => return err,
            };
        }
    }.check, .{});
}
