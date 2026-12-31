//! Match every edit on the same LF view. Map back to byte spans before writing.
const std = @import("std");
const Allocator = std.mem.Allocator;
const mem = std.mem;
pub const Edit = struct { old: []const u8, new: []const u8 };
const Span = struct {
    start: usize,
    end: usize,
    index: usize,
    fn less(_: void, a: Span, b: Span) bool {
        return a.start < b.start;
    }
};
pub const Failure = union(enum) { missing: usize, ambiguous: struct { index: usize, count: usize }, overlap: struct { first: usize, second: usize } };
pub const Result = union(enum) { success: []const u8, failure: Failure };

fn lf(a: Allocator, data: []const u8) ![]const u8 {
    if (mem.find(u8, data, "\r\n") == null) return data;
    return mem.replaceOwned(u8, a, data, "\r\n", "\n");
}
fn crlf(data: []const u8, start: usize) bool {
    const newline = mem.findScalarPos(u8, data, start, '\n') orelse mem.findScalarLast(u8, data[0..start], '\n') orelse return false;
    return newline > 0 and data[newline - 1] == '\r';
}
pub fn apply(a: Allocator, input: []const u8, edits: []const Edit) !Result {
    if (edits.len == 0 or edits.len > 128 or input.len > 8 * 1024 * 1024) return error.InvalidEdit;
    if (!std.unicode.utf8ValidateSlice(input) or mem.findScalar(u8, input, 0) != null) return error.BinaryFile;
    const bom: usize = if (mem.startsWith(u8, input, "\xef\xbb\xbf")) 3 else 0;
    const view = try lf(a, input[bom..]);
    const spans = try a.alloc(Span, edits.len);
    for (edits, spans, 0..) |edit, *span, i| {
        if (edit.old.len == 0) return error.InvalidEdit;
        const old = try lf(a, edit.old);
        const first = mem.find(u8, view, old) orelse return .{ .failure = .{ .missing = i } };
        var count: usize = 1;
        var at = first + 1;
        while (mem.findPos(u8, view, at, old)) |match| {
            count += 1;
            at = match + 1;
        }
        if (count > 1) return .{ .failure = .{ .ambiguous = .{ .index = i, .count = count } } };
        span.* = .{ .start = first, .end = first + old.len, .index = i };
    }
    mem.sort(Span, spans, {}, Span.less);
    for (spans[1..], spans[0 .. spans.len - 1]) |cur, prior| {
        if (cur.start < prior.end) return .{ .failure = .{ .overlap = .{ .first = prior.index, .second = cur.index } } };
    }
    var logical: usize = 0;
    var raw = bom;
    var previous: usize = 0;
    var out: std.ArrayList(u8) = .empty;
    for (spans) |span| {
        var begin: usize = undefined;
        for ([_]usize{ span.start, span.end }, 0..) |boundary, j| {
            while (logical < boundary) : (logical += 1) {
                raw += if (mem.startsWith(u8, input[raw..], "\r\n")) @as(usize, 2) else 1;
            }
            if (j == 0) begin = raw;
        }
        const replacement = try lf(a, edits[span.index].new);
        const bytes = if (crlf(input, begin)) try mem.replaceOwned(u8, a, replacement, "\n", "\r\n") else replacement;
        if (out.items.len + begin - previous + bytes.len > 8 * 1024 * 1024) return error.FileTooLarge;
        try out.appendSlice(a, input[previous..begin]);
        try out.appendSlice(a, bytes);
        previous = raw;
    }
    if (out.items.len + input.len - previous > 8 * 1024 * 1024) return error.FileTooLarge;
    try out.appendSlice(a, input[previous..]);
    return .{ .success = out.items };
}
