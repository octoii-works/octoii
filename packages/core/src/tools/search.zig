//! Bounded workspace queries. Sorting happens before pagination.
const std = @import("std");
const Pattern = @import("pattern.zig").Pattern;
const env = @import("../env.zig");
const Allocator = std.mem.Allocator;

pub const Glob = struct {
    pattern: []const u8,
    path: []const u8 = ".",
    hidden: bool = false,
    offset: u32 = 0,
    limit: u16 = 100,
};

pub const Grep = struct {
    pattern: []const u8,
    path: []const u8 = ".",
    include: []const u8 = "**",
    literal: bool = false,
    ignore_case: bool = false,
    hidden: bool = false,
    offset: u32 = 0,
    limit: u16 = 100,
};

pub const Query = union(enum) { glob: Glob, grep: Grep };
const Hit = struct {
    path: []const u8,
    line: ?usize = null,
    text: ?[]const u8 = null,
    truncated: ?bool = null,
};

fn escape(out: *std.ArrayList(u8), arena: Allocator, c: u8) !void {
    if (std.mem.findScalar(u8, "\\.^$|()[]*+?{}", c) != null) try out.append(arena, '\\');
    try out.append(arena, c);
}

// '**/' consumes zero or more complete path segments. Ordinary '*' and '?'
// never consume a slash. Bracketed route names are literal.
fn globPattern(arena: Allocator, raw: []const u8) !Pattern {
    if (raw.len == 0 or raw.len > 1024) return error.InvalidPattern;
    var out: std.ArrayList(u8) = .empty;
    try out.append(arena, '^');
    var brace = false;
    var i: usize = 0;
    while (i < raw.len) : (i += 1) {
        const c = raw[i];
        switch (c) {
            '*' => {
                if ((i == 0 or raw[i - 1] == '/') and std.mem.startsWith(u8, raw[i..], "**/")) {
                    try out.appendSlice(arena, "(.*/)?");
                    i += 2;
                } else if (std.mem.eql(u8, raw[i..], "**") and (i == 0 or raw[i - 1] == '/')) {
                    try out.appendSlice(arena, ".*");
                    i += 1;
                } else try out.appendSlice(arena, "[^/]*");
            },
            '?' => try out.appendSlice(arena, "[^/]"),
            '{' => {
                if (brace) return error.InvalidPattern;
                brace = true;
                try out.append(arena, '(');
            },
            '}' => {
                if (!brace) return error.InvalidPattern;
                brace = false;
                try out.append(arena, ')');
            },
            ',' => try out.append(arena, if (brace) '|' else ','),
            else => try escape(&out, arena, c),
        }
    }
    if (brace) return error.InvalidPattern;
    try out.append(arena, '$');
    return Pattern.compile(arena, out.items, false);
}

fn linePattern(arena: Allocator, g: Grep) !Pattern {
    if (g.pattern.len == 0 or g.pattern.len > 1024) return error.InvalidPattern;
    if (!g.literal) return Pattern.compile(arena, g.pattern, g.ignore_case);
    var out: std.ArrayList(u8) = .empty;
    for (g.pattern) |c| try escape(&out, arena, c);
    return Pattern.compile(arena, out.items, g.ignore_case);
}

fn less(_: void, a: []const u8, b: []const u8) bool {
    return std.mem.order(u8, a, b) == .lt;
}

fn preview(line: []const u8, end: usize) []const u8 {
    if (line.len <= 512) return line;
    var start = @min(end -| 384, line.len - 512);
    // Moving the start backwards can lose the end of a match at EOF.
    while (start < line.len and line[start] & 0xc0 == 0x80) start += 1;
    var stop = @min(line.len, start + 512);
    while (stop < line.len and line[stop] & 0xc0 == 0x80) stop -= 1;
    return line[start..stop];
}

const Walker = struct {
    fs: env.FileSystem,
    io: std.Io,
    a: Allocator,
    filter: Pattern,
    basename: bool,
    hidden: bool,
    budget: usize = 64 * 1024 * 1024,
    remaining: usize = 16384,
    paths: std.ArrayList([]const u8) = .empty,
    fn walk(self: *Walker, path: []const u8, rel: []const u8, depth: usize) anyerror!void {
        if (depth > 64 or self.remaining == 0) return error.SearchBudgetExceeded;
        const dir = try self.fs.openDir(self.io, self.a, path);
        defer dir.close(self.io);
        while (try dir.next(self.io)) |entry| {
            if (self.remaining == 0) return error.SearchBudgetExceeded;
            self.remaining -= 1;
            const n = entry.name;
            if (n.len == 0 or n.len > 4096 or !std.unicode.utf8ValidateSlice(n) or std.mem.findScalar(u8, n, '/') != null or
                (self.fs.path_style == .windows and std.mem.findScalar(u8, n, '\\') != null) or std.mem.eql(u8, n, "..") or std.mem.eql(u8, n, ".")) return error.InvalidPath;
            if (!self.hidden and n[0] == '.') continue;
            const sub = try env.join(self.a, self.fs.path_style, path, n);
            const key = if (rel.len == 0) try self.a.dupe(u8, n) else try env.join(self.a, .posix, rel, n);
            if (entry.kind == .directory) try self.walk(sub, key, depth + 1) else if (entry.kind == .file and try self.filter.find(if (self.basename) n else key, &self.budget) != null) try self.paths.append(self.a, sub);
        }
    }
};

pub fn run(a: Allocator, io: std.Io, environment: env.ExecutionEnv, q: Query) ![]const u8 {
    const scope: Glob = switch (q) {
        .glob => |g| g,
        .grep => |g| .{ .pattern = g.include, .path = g.path, .hidden = g.hidden, .offset = g.offset, .limit = g.limit },
    };
    const path = try environment.resolve(a, scope.path);
    var w = Walker{ .fs = environment.fs, .io = io, .a = a, .filter = try globPattern(a, scope.pattern), .hidden = scope.hidden, .basename = std.mem.findScalar(u8, scope.pattern, '/') == null };
    const info = try w.fs.stat(w.fs.context, io, path);
    if (info.kind == .directory) try w.walk(path, "", 0) else if (info.kind == .file) {
        const base = if (w.fs.path_style == .windows) std.fs.path.basenameWindows(path) else std.fs.path.basenamePosix(path);
        if (try w.filter.find(base, &w.budget) != null) try w.paths.append(a, path);
    } else return error.InvalidPath;
    std.mem.sort([]const u8, w.paths.items, {}, less);
    const regex = if (q == .grep) try linePattern(a, q.grep) else null;
    var hits: std.ArrayList(Hit) = .empty;
    var paths: std.ArrayList([]const u8) = .empty;
    var skip = scope.offset;
    var bytes: usize = 64 * 1024 * 1024;
    var space: usize = 50 * 1024 - 128;
    var more = false;
    files: for (w.paths.items) |file| {
        const re = regex orelse {
            if (skip > 0) {
                skip -= 1;
                continue;
            }
            const size = (try std.json.Stringify.valueAlloc(a, file, .{})).len + 1;
            if (paths.items.len == scope.limit or size > space) {
                more = true;
                break;
            }
            space -= size;
            try paths.append(a, file);
            continue;
        };
        var scratch = std.heap.ArenaAllocator.init(a);
        defer scratch.deinit();
        const text = w.fs.readAll(io, scratch.allocator(), file, bytes) catch |err| switch (err) {
            error.FileTooLarge => return error.SearchBudgetExceeded,
            else => return err,
        };
        bytes -= text.len;
        if (std.mem.findScalar(u8, text, 0) != null or !std.unicode.utf8ValidateSlice(text)) continue;
        var start: usize = 0;
        var line_no: usize = 1;
        while (start < text.len) : (line_no += 1) {
            const end = std.mem.findScalarPos(u8, text, start, '\n') orelse text.len;
            const line = std.mem.trimEnd(u8, text[start..end], "\r");
            start = end + 1;
            const pos = try re.find(line, &w.budget) orelse continue;
            if (skip > 0) {
                skip -= 1;
                continue;
            }
            const part = preview(line, pos);
            const hit = Hit{ .path = file, .text = try a.dupe(u8, part), .line = line_no, .truncated = part.len != line.len };
            const size = (try std.json.Stringify.valueAlloc(a, hit, .{})).len + 1;
            if (hits.items.len == scope.limit or size > space) {
                more = true;
                break :files;
            }
            space -= size;
            try hits.append(a, hit);
        }
    }
    const count = if (q == .grep) hits.items.len else paths.items.len;
    if (more and count == 0) return error.ResultTooLarge;
    const next: ?u64 = if (more) @as(u64, scope.offset) + count else null;
    const opts = std.json.Stringify.Options{ .emit_null_optional_fields = false };
    if (q == .glob) return std.json.Stringify.valueAlloc(a, .{ .paths = paths.items, .nextOffset = next }, opts);
    return std.json.Stringify.valueAlloc(a, .{ .matches = hits.items, .nextOffset = next }, opts);
}
