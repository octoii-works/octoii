//! Managed files are identified by structured tool metadata, never by scanning prose.
const std = @import("std");
const msg = @import("../message.zig");
const A = std.mem.Allocator;
const Text = []const u8;
const eq = std.mem.eql;
const Json = std.json.Value;

pub const Imports = std.array_hash_map.Auto(Import, void);

/// A source may supply arbitrary chunk sizes, but never more than the declared
/// length or the per-kind limit. The caller owns the provisional destination.
pub const Stream = struct {
    writer: *std.Io.Writer,
    remaining: u64,
    hash: std.crypto.hash.Blake3 = .init(.{}),
    failed: bool = false,

    pub fn writeAll(self: *Stream, bytes: Text) !void {
        errdefer self.failed = true;
        if (self.failed or bytes.len > self.remaining) return error.AttachmentTooLarge;
        try self.writer.writeAll(bytes);
        self.hash.update(bytes);
        self.remaining -= bytes.len;
    }
};

pub const Import = struct {
    kind: enum { image, output, shell },
    digest: [32]u8,
    shell_id: [16]u8 = @splat(0),
    size: ?u64 = null,

    pub fn image(blob: Text) !Import {
        return .{ .kind = .image, .digest = try hex(32, blob) };
    }

    /// Publish the destination only after success. Discard it on any error.
    pub fn copyTo(self: Import, source: anytype, writer: *std.Io.Writer) !void {
        const limit: u64 = if (self.kind == .shell) 64 * 1024 * 1024 else 16 * 1024 * 1024;
        if ((self.size orelse 0) > limit) return error.AttachmentTooLarge;
        var stream = Stream{ .writer = writer, .remaining = self.size orelse limit };
        try source.streamAttachment(self, &stream);
        if (stream.failed or (self.size != null and stream.remaining != 0)) return error.Corrupt;
        var actual: [32]u8 = undefined;
        stream.hash.final(&actual);
        if (!std.meta.eql(actual, self.digest)) return error.Corrupt;
        try writer.flush();
    }

    pub fn filename(self: Import, buf: *[64]u8) Text {
        if (self.kind == .shell) {
            const name = "shell-" ++ std.fmt.bytesToHex(self.shell_id, .lower) ++ ".out";
            @memcpy(buf[0..name.len], name);
            return buf[0..name.len];
        }
        buf.* = std.fmt.bytesToHex(self.digest, .lower);
        return buf;
    }
};

fn hex(comptime n: usize, str: Text) ![n]u8 {
    var result: [n]u8 = undefined;
    if (str.len != 2 * n) return error.InvalidDigest;
    _ = std.fmt.hexToBytes(&result, str) catch return error.InvalidDigest;
    if (!eq(u8, str, &std.fmt.bytesToHex(result, .lower))) return error.InvalidDigest;
    return result;
}

fn number(value: Json) !u64 {
    if (value == .number_string) return std.fmt.parseUnsigned(u64, value.number_string, 10) catch error.InvalidOutput;
    if (value != .integer or value.integer < 0) return error.InvalidOutput;
    return @intCast(value.integer);
}

pub const Managed = struct {
    file: Import,
    path: ?Text,
    expires: ?u64,
};

pub fn managed(r: msg.ToolResultMessage) !?Managed {
    const shell = eq(u8, r.name, "shell");
    if (!shell and !eq(u8, r.name, "execute")) return null;
    return parseManaged(r.details orelse return null, shell);
}

fn parseManaged(d: Json, shell: bool) !?Managed {
    if (d != .object or d.object.contains("expired")) return null;
    const blob = d.object.get("blob") orelse return null;
    if (blob != .string) return error.InvalidOutput;
    const size = try number(d.object.get(if (shell) "totalBytes" else "size") orelse return error.InvalidOutput);
    if (size > (if (shell) @as(u64, 64) else 16) * 1024 * 1024) return error.InvalidOutput;
    const path = d.object.get("fullOutputPath");
    if (path != null and path.? != .string) return error.InvalidPath;
    var file = Import{ .kind = if (shell) .shell else .output, .digest = try hex(32, blob.string), .size = size };
    if (shell) {
        const id = d.object.get("shellId") orelse return error.InvalidOutput;
        if (id != .string) return error.InvalidOutput;
        file.shell_id = try hex(16, id.string);
    }
    return .{ .file = file, .path = if (path) |p| p.string else null, .expires = if (d.object.get("expiresAt")) |v| try number(v) else null };
}

pub fn stamp(a: A, r: *msg.ToolResultMessage, timestamp: u64, days: ?u32) !void {
    const ttl = days orelse return;
    const ref = try managed(r.*) orelse return;
    if (ref.expires != null) return;
    const deadline = timestamp +| @as(u64, ttl) * std.time.ms_per_day;
    if (deadline > std.math.maxInt(i64)) return;
    try r.details.?.object.put(a, "expiresAt", .{ .integer = @intCast(deadline) });
}

pub fn checkPath(a: A, ref: Managed, root: ?Text) !void {
    const path = ref.path orelse return;
    var buf: [64]u8 = undefined;
    const expected = try std.fs.path.join(a, &.{ root orelse return error.InvalidPath, ref.file.filename(&buf) });
    if (!eq(u8, path, expected)) return error.InvalidPath;
}

/// Shell deliveries keep their own deadlines across script replay.
pub fn nested(r: msg.ToolResultMessage) ![]Json {
    if (!eq(u8, r.name, "execute")) return &.{};
    const details = r.details orelse return &.{};
    if (details != .object) return &.{};
    const items = details.object.get("shellOutputs") orelse return &.{};
    if (items != .array or items.array.items.len > 128) return error.InvalidOutput;
    return items.array.items;
}

pub fn shellRef(details: Json) !?Managed {
    if (details != .object) return error.InvalidOutput;
    return parseManaged(details, true);
}

fn relocate(a: A, list: *Imports, details: *Json, ref: Managed, source: ?Text, target: ?Text, timestamp: u64) !?Text {
    try checkPath(a, ref, source);
    const expired = if (ref.expires) |deadline| timestamp >= deadline else false;
    var buf: [64]u8 = undefined;
    const path = if (!expired and target != null) try std.fs.path.join(a, &.{ target.?, ref.file.filename(&buf) }) else null;
    if (!expired) try list.put(a, ref.file, {});
    _ = details.object.orderedRemove("fullOutputPath");
    if (path) |p| try details.object.put(a, "fullOutputPath", .{ .string = p });
    if (expired) {
        _ = details.object.orderedRemove("blob");
        _ = details.object.orderedRemove("shellId");
        try details.object.put(a, "expired", .{ .bool = true });
    }
    return path;
}

pub fn collectImages(a: A, list: *Imports, content: []const msg.Content) !void {
    for (content) |part| if (part == .image) {
        try list.put(a, try Import.image(part.image.blob), {});
    };
}

pub fn inherit(a: A, list: *Imports, m: *msg.Message, source: ?Text, target: ?Text, timestamp: u64) !void {
    const content = switch (m.*) {
        .user => |u| u.content,
        .tool_result => |r| r.content,
        else => return,
    };
    try collectImages(a, list, content);
    if (m.* != .tool_result) return;
    const r = &m.tool_result;
    for (try nested(r.*)) |*meta| {
        const shell = try shellRef(meta.*) orelse continue;
        _ = try relocate(a, list, meta, shell, source, target, timestamp);
    }
    const ref = try managed(r.*) orelse return;
    const path = try relocate(a, list, &r.details.?, ref, source, target, timestamp);
    const details = &r.details.?.object;
    const expired = details.contains("expired");
    const blocks = try a.dupe(msg.Content, content);
    r.content = blocks;
    const unavailable = if (expired) "Output expired." else "No file path available.";
    if (ref.file.kind == .shell) {
        if (blocks.len != 1 or blocks[0] != .text) return error.InvalidOutput;
        const suffix = try std.mem.concat(a, u8, &.{ " ", ref.path orelse "No file path available." });
        const text = blocks[0].text.text;
        if (!std.mem.endsWith(u8, text, suffix)) return error.InvalidOutput;
        blocks[0].text.text = try std.fmt.allocPrint(a, "{s} {s}", .{ text[0 .. text.len - suffix.len], path orelse unavailable });
    } else {
        const index = try number(details.get("markerIndex") orelse return error.InvalidOutput);
        if (index >= blocks.len or blocks[@intCast(index)] != .text) return error.InvalidOutput;
        const block = &blocks[@intCast(index)].text;
        if (!eq(u8, block.text, try marker(a, ref.path, "No file path available."))) return error.InvalidOutput;
        block.text = try marker(a, path, unavailable);
    }
}

pub fn marker(a: A, path: ?Text, unavailable: Text) !Text {
    if (path) |p| return std.fmt.allocPrint(a, "\n[Output omitted. Full output: {s}]\n", .{p});
    return std.fmt.allocPrint(a, "\n[Output omitted. {s}]\n", .{unavailable});
}

/// The host definitively failed to publish the optional Code Mode transcript.
/// Replace only its generated marker. Preserve user text and nested shell logs.
pub fn withoutTranscript(a: A, original: msg.ToolResultMessage, digest: [32]u8) !?msg.ToolResultMessage {
    const ref = try managed(original) orelse return null;
    if (ref.file.kind != .output or !std.meta.eql(ref.file.digest, digest)) return null;
    var result = original;
    var details = try @import("../tools.zig").cloneJson(a, original.details.?);
    const index = try number(details.object.get("markerIndex") orelse return error.InvalidOutput);
    const content = try a.dupe(msg.Content, original.content);
    if (index >= content.len or content[@intCast(index)] != .text) return error.InvalidOutput;
    const block = &content[@intCast(index)].text;
    if (!eq(u8, block.text, try marker(a, ref.path, "No file path available."))) return error.InvalidOutput;
    block.text = try marker(a, null, "Could not save full output.");
    for ([_]Text{ "fullOutputPath", "blob", "expiresAt", "markerIndex" }) |key| _ = details.object.orderedRemove(key);
    result.content = content;
    result.details = details;
    result.diagnostics = try std.mem.concat(a, msg.Diagnostic, &.{ original.diagnostics, &.{.{ .severity = .warn, .code = "output_unavailable", .message = "Could not save full output." }} });
    return result;
}
