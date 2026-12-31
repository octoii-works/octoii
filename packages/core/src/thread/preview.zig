//! Bound visible tool text without changing image order or structured values.
const std = @import("std");
const msg = @import("../message.zig");
const capture = @import("../env/output.zig");
const outputs = @import("../storage/outputs.zig");
const A = std.mem.Allocator;
const Text = []const u8;
const Content = msg.Content;
pub const maximum = capture.max_bytes;
pub const minimum = 256;
const omitted = "\n[Output shortened]\n";

fn lines(text: Text) usize {
    return std.mem.countScalar(u8, text, '\n') + @as(usize, @intFromBool(text.len != 0 and text[text.len - 1] != '\n'));
}

const Space = struct {
    bytes: usize,
    rows: usize,

    fn take(self: *Space, text: Text, tail: bool) Text {
        if (self.rows == 0 or self.bytes == 0) return "";
        var n = @min(text.len, self.bytes);
        const part = if (tail) text[text.len - n ..] else text[0..n];
        var remaining = self.rows;
        if (tail) {
            var i = n;
            while (i > 0) {
                i -= 1;
                if (part[i] == '\n' and i + 1 != part.len) {
                    remaining -= 1;
                    if (remaining == 0) {
                        n = part.len - i - 1;
                        break;
                    }
                }
            }
            while (n > 0 and text[text.len - n] & 0xc0 == 0x80) n -= 1;
        } else {
            for (part, 0..) |ch, i| if (ch == '\n') {
                remaining -= 1;
                if (remaining == 0) {
                    n = i + 1;
                    break;
                }
            };
            while (n > 0 and n < text.len and text[n] & 0xc0 == 0x80) n -= 1;
        }
        const kept = if (tail) text[text.len - n ..] else text[0..n];
        self.bytes -= kept.len;
        self.rows -= lines(kept);
        if (kept.len < text.len) self.bytes = 0;
        return kept;
    }
};

/// Retain only references already visible in the final content. Never undo
/// a hook's redaction by copying a path from private details into model text.
pub fn limit(a: A, r: *msg.ToolResultMessage, cap: usize) !void {
    var bytes: usize = 0;
    var rows: usize = 0;
    for (r.content) |block| if (block == .text) {
        bytes += block.text.text.len;
        rows += lines(block.text.text);
    };
    if (bytes <= cap and rows <= capture.max_lines) return;

    var marker: ?usize = null;
    var tail_min: usize = 0;
    if (try outputs.managed(r.*)) |ref| {
        if (ref.file.kind == .output) {
            const label = try outputs.marker(a, ref.path, "No file path available.");
            for (r.content, 0..) |block, i| if (block == .text and std.mem.eql(u8, block.text.text, label)) {
                marker = i;
                break;
            };
        } else if (ref.path) |path| {
            if (r.content.len == 1 and r.content[0] == .text and std.mem.endsWith(u8, r.content[0].text.text, path))
                tail_min = path.len + 1;
        }
    }

    const label = if (marker) |i| r.content[i].text.text else omitted;
    const available = cap -| label.len;
    const row_budget = capture.max_lines -| (lines(label) + 2);
    const shell = std.mem.eql(u8, r.name, "shell");
    const suffix = @max(if (shell) available else available / 2, tail_min);
    const head_rows = if (shell) 0 else row_budget / 2;
    var head: Space = .{ .bytes = available -| suffix, .rows = head_rows };
    var tail: Space = .{ .bytes = suffix, .rows = row_budget - head_rows };
    const blocks = try a.dupe(Content, r.content);
    var first_gap: ?usize = null;
    for (blocks, 0..) |*block, i| {
        if (block.* != .text or marker == i) continue;
        const raw = block.text.text;
        block.text.text = head.take(raw, false);
        if (raw.len != block.text.text.len and first_gap == null) first_gap = i;
    }
    var n = blocks.len;
    while (n > 0) {
        n -= 1;
        if (blocks[n] != .text or marker == n) continue;
        const prefix = blocks[n].text.text;
        const end = tail.take(r.content[n].text.text[prefix.len..], true);
        if (marker == null and first_gap == n) {
            blocks[n].text.text = try std.mem.concat(a, u8, &.{ prefix, label, end });
        } else if (end.len != 0) {
            blocks[n].text.text = if (prefix.len == 0) end else try std.mem.concat(a, u8, &.{ prefix, end });
        }
    }
    r.content = blocks;
}
