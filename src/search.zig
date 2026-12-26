//! Bounded workspace queries. Sorting happens before pagination.
const std = @import("std");
const Pattern = @import("pattern.zig").Pattern;
const Workspace = @import("workspace.zig").Workspace;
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
    ignoreCase: bool = false,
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
    if (std.mem.indexOfScalar(u8, "\\.^$|()[]*+?{}", c) != null) try out.append(arena, '\\');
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
    if (!g.literal) return Pattern.compile(arena, g.pattern, g.ignoreCase);
    var out: std.ArrayList(u8) = .empty;
    for (g.pattern) |c| try escape(&out, arena, c);
    return Pattern.compile(arena, out.items, g.ignoreCase);
}

fn less(_: void, a: []const u8, b: []const u8) bool {
    return std.mem.order(u8, a, b) == .lt;
}

fn relative(path: []const u8, root: []const u8) ?[]const u8 {
    if (std.mem.eql(u8, root, ".")) return path;
    if (std.mem.eql(u8, root, path)) return std.fs.path.basenamePosix(path);
    if (!std.mem.startsWith(u8, path, root) or path.len <= root.len or path[root.len] != '/') return null;
    return path[root.len + 1 ..];
}

fn preview(line: []const u8, end: usize) []const u8 {
    if (line.len <= 512) return line;
    var start = @min(end -| 384, line.len - 512);
    while (start > 0 and line[start] & 0xc0 == 0x80) start -= 1;
    var stop = start + 512;
    while (stop < line.len and line[stop] & 0xc0 == 0x80) stop -= 1;
    return line[start..stop];
}

const Page = struct {
    hits: []Hit,
    skip: usize,
    count: usize = 0,
    // Bound the worst-case JSON encoding, including control escapes.
    bytes: usize = 64 * 1024 - 256,

    fn append(self: *Page, hit: Hit) bool {
        if (self.skip > 0) {
            self.skip -= 1;
            return true;
        }
        const cost = 96 + 6 * (hit.path.len + (if (hit.text) |t| t.len else 0));
        if (self.count == self.hits.len or cost > self.bytes) return false;
        self.hits[self.count] = hit;
        self.count += 1;
        self.bytes -= cost;
        return true;
    }
};

/// The caller owns the returned JSON page. Offsets count matching rows.
pub fn query(gpa: Allocator, ws: *const Workspace, input: Query) ![]u8 {
    return queryWithReader(gpa, ws, input, ws);
}

pub fn queryWithReader(gpa: Allocator, ws: *const Workspace, input: Query, reader: anytype) ![]u8 {
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const arena = scratch.allocator();
    const scope: Glob = switch (input) {
        .glob => |g| g,
        .grep => |g| .{ .pattern = g.include, .path = g.path, .hidden = g.hidden, .limit = g.limit, .offset = g.offset },
    };
    if (scope.limit == 0 or scope.limit > 200) return error.InvalidLimit;
    const root = std.mem.trimEnd(u8, scope.path, "/");
    if (root.len == 0 or root.len > 4096) return error.InvalidPath;
    const filter = try globPattern(arena, scope.pattern);
    const basename = std.mem.indexOfScalar(u8, scope.pattern, '/') == null;
    const regex = if (input == .grep) try linePattern(arena, input.grep) else null;
    if (ws.files.count() > 16384) return error.SearchBudgetExceeded;
    var budget: usize = 64 * 1024 * 1024;
    var bytes: usize = 8 * 1024 * 1024;
    const paths = try arena.alloc([]const u8, ws.files.count());
    var count: usize = 0;
    var it = ws.files.keyIterator();
    while (it.next()) |key| {
        const path = key.*;
        if (path.len > 4096 or !std.unicode.utf8ValidateSlice(path)) return error.InvalidPath;
        const rel = relative(path, root) orelse continue;
        if (rel.len == 0) continue;
        if (!scope.hidden and (rel[0] == '.' or std.mem.indexOf(u8, rel, "/.") != null)) continue;
        if (try filter.find(if (basename) std.fs.path.basenamePosix(rel) else rel, &budget) == null) continue;
        paths[count] = path;
        count += 1;
    }
    std.mem.sort([]const u8, paths[0..count], {}, less);
    var page: Page = .{ .hits = try arena.alloc(Hit, scope.limit), .skip = scope.offset };
    var more = false;
    files: for (paths[0..count]) |path| {
        const re = regex orelse {
            if (!page.append(.{ .path = path })) {
                more = true;
                break;
            }
            continue;
        };
        const text = (try reader.read(path)).text;
        if (text.len > bytes) return error.SearchBudgetExceeded;
        bytes -= text.len;
        if (std.mem.indexOfScalar(u8, text, 0) != null or !std.unicode.utf8ValidateSlice(text)) continue;
        var start: usize = 0;
        var number: usize = 1;
        while (start < text.len) : (number += 1) {
            const end = std.mem.indexOfScalarPos(u8, text, start, '\n') orelse text.len;
            const line = std.mem.trimEnd(u8, text[start..end], "\r");
            start = end + 1;
            const match = try re.find(line, &budget) orelse continue;
            const part = preview(line, match);
            if (!page.append(.{ .path = path, .line = number, .text = part, .truncated = part.len != line.len })) {
                more = true;
                break :files;
            }
        }
    }
    const next: ?usize = if (more) scope.offset + page.count else null;
    return std.json.Stringify.valueAlloc(gpa, .{ .matches = page.hits[0..page.count], .nextOffset = next }, .{ .emit_null_optional_fields = false });
}

const testing = std.testing;

fn fixtures(gpa: Allocator) !void {
    var ws: Workspace = .{};
    defer ws.deinit(gpa);
    try ws.put(gpa, "src/z/b.zig", "skip\nconst One = 12;\r\nconst Two = 2;");
    try ws.put(gpa, "src/a.ts", "const Three = 3;");
    try ws.put(gpa, "src/.cache/types.ts", "const Hidden = 4;");
    try ws.put(gpa, "src2/other.ts", "const Other = 5;");
    try ws.put(gpa, "src/z/binary.ts", "const Binary = 7;\x00");
    const page = try query(gpa, &ws, .{ .glob = .{ .pattern = "src/**/*.{zig,ts}", .limit = 2 } });
    defer gpa.free(page);
    try testing.expectEqualStrings(
        \\{"matches":[{"path":"src/a.ts"},{"path":"src/z/b.zig"}],"nextOffset":2}
    , page);
    const result = try query(gpa, &ws, .{ .grep = .{ .path = "src", .pattern = "^CONST (One|Two|Three) = \\d+;$", .ignoreCase = true, .include = "*.{zig,ts}", .offset = 1, .limit = 1 } });
    defer gpa.free(result);
    try testing.expectEqualStrings(
        \\{"matches":[{"path":"src/z/b.zig","line":2,"text":"const One = 12;","truncated":false}],"nextOffset":2}
    , result);
}

test "recursive glob and grep pagination are stable across allocation failures" {
    try testing.checkAllAllocationFailures(testing.allocator, fixtures, .{});
}

test "literal metacharacters, hidden paths, long lines and binary detection" {
    var ws: Workspace = .{};
    const gpa = testing.allocator;
    defer ws.deinit(gpa);
    var line: [1500]u8 = @splat('x');
    @memcpy(line[1497..], "a|b");
    try ws.put(gpa, ".index/[id].ts", &line);
    try ws.put(gpa, "other.ts", "a|b\x00binary");
    const result = try query(gpa, &ws, .{ .grep = .{ .pattern = "a|b", .literal = true, .hidden = true } });
    defer gpa.free(result);
    try testing.expect(std.mem.find(u8, result, "a|b") != null);
    try testing.expect(std.mem.find(u8, result, "other.ts") == null);
    try testing.expect(std.mem.find(u8, result, "\"truncated\":true") != null);
    const last = try query(gpa, &ws, .{ .glob = .{ .pattern = "[id].?s", .hidden = true } });
    defer gpa.free(last);
    try testing.expectEqualStrings(
        \\{"matches":[{"path":".index/[id].ts"}]}
    , last);
}

test "invalid and expensive expressions fail without backtracking" {
    var state = std.heap.ArenaAllocator.init(testing.allocator);
    defer state.deinit();
    for ([_][]const u8{ "", "(", "a**", "a|", "[", "[z-a]", "\\1", "a{3}" }) |bad| {
        try testing.expectError(error.InvalidPattern, Pattern.compile(state.allocator(), bad, false));
    }
    const re = try Pattern.compile(state.allocator(), "^(a+)+b$", false);
    var budget: usize = 100;
    try testing.expectError(error.SearchBudgetExceeded, re.find("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", &budget));
}

test "fuzz glob and regex grammars" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var buf: [128]u8 = undefined;
            const src = buf[0..smith.slice(&buf)];
            var state = std.heap.ArenaAllocator.init(testing.allocator);
            defer state.deinit();
            for ([_]bool{ false, true }) |glob| {
                const compiled = if (glob) globPattern(state.allocator(), src) else Pattern.compile(state.allocator(), src, false);
                const re = compiled catch |err| switch (err) {
                    error.OutOfMemory => return err,
                    else => continue,
                };
                var budget: usize = 100000;
                _ = try re.find("src/hello.zig", &budget);
            }
        }
    }.check, .{});
}

/// Search a single large file without keeping its contents in memory. The
/// caller bounds file size and holds the shared lock through the final stat.
pub fn streamFile(arena: Allocator, file: *std.Io.Reader, args: Grep) ![]const u8 {
    if (args.limit == 0 or args.limit > 200) return error.InvalidLimit;
    var budget: usize = 256 * 1024 * 1024;
    const filter = try globPattern(arena, args.include);
    const regex = try linePattern(arena, args);
    var page: Page = .{ .hits = try arena.alloc(Hit, args.limit), .skip = args.offset };
    var next: ?usize = null;
    const name = std.fs.path.basenamePosix(args.path);
    if ((args.hidden or name[0] != '.') and try filter.find(name, &budget) != null) {
        var number: usize = 0;
        while (try file.takeDelimiter('\n')) |data| {
            number += 1;
            const line = std.mem.trimEnd(u8, data, "\r");
            if (!std.unicode.utf8ValidateSlice(line) or std.mem.findScalar(u8, line, 0) != null) return error.UnsupportedBinary;
            const end = try regex.find(line, &budget) orelse continue;
            const part = preview(line, end);
            if (page.skip != 0) {
                page.skip -= 1;
                continue;
            }
            if (!page.append(.{ .path = args.path, .line = number, .text = try arena.dupe(u8, part), .truncated = line.len != part.len })) {
                next = try std.math.add(usize, args.offset, page.count);
                break;
            }
        }
    }
    return std.json.Stringify.valueAlloc(arena, .{ .matches = page.hits[0..page.count], .nextOffset = next }, .{ .emit_null_optional_fields = false });
}
