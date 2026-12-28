//! Host-side discovery. All returned slices belong to the request arena.
const std = @import("std");
const env = @import("../env.zig");
const Ticket = @import("../ids.zig").Ticket;
const Allocator = std.mem.Allocator;
const eql = std.mem.eql;
const Text = []const u8;

pub const Request = struct {
    ticket: Ticket,
    binding: Text,
    query: union(enum) { initial, paths: []const Text },
    // Recheck the retained file scopes as part of rebuilding the baseline.
    retained_paths: []const Text = &.{},
};

pub const Instruction = struct {
    path: Text,
    // Null means the scope was checked and no file exists there.
    content: ?Text,

    pub fn version(self: Instruction) ?[32]u8 {
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(self.content orelse return null, &digest, .{});
        return digest;
    }
};

pub const Skill = struct { name: Text, description: Text, path: Text };
pub const Materials = struct {
    instructions: []const Instruction = &.{},
    skills: []const Skill = &.{},
    diagnostics: []const Text = &.{},
};

pub const Discovery = struct {
    ticket: Ticket,
    binding: Text,
    timestamp: u64,
    result: union(enum) { found: Materials, failed },
};

pub fn discover(e: env.ExecutionEnv, io: std.Io, a: Allocator, request: Request, timestamp: u64) !Discovery {
    var scan: Scan = .{ .e = e, .io = io, .a = a };
    var result: Discovery = .{ .ticket = request.ticket, .binding = request.binding, .timestamp = timestamp, .result = .failed };
    const found = scan.run(request) catch |err| switch (err) {
        error.OutOfMemory, error.Canceled => return err,
        else => return result,
    };
    result.result = .{ .found = found };
    return result;
}

const Scan = struct {
    e: env.ExecutionEnv,
    io: std.Io,
    a: Allocator,
    sources: std.ArrayList(Instruction) = .empty,
    skills: std.ArrayList(Skill) = .empty,
    issues: std.ArrayList(Text) = .empty,
    remaining: usize = 256 * 1024,
    visits: usize = 0,

    fn run(s: *Scan, req: Request) !Materials {
        const root = try s.canonical(s.e.root orelse s.e.cwd);
        switch (req.query) {
            .initial => {
                if (s.e.home) |home| try s.instruction(try s.join(home, ".octoii"));
                try s.instruction(root);
                try s.ancestors(root, try s.canonical(s.e.cwd));
                try s.index(root);
                if (req.retained_paths.len > 128) return error.TooManySources;
                for (req.retained_paths) |path| try s.pathScopes(root, path);
                if (s.e.home) |home| try s.index(home);
                std.mem.sort(Skill, s.skills.items, {}, struct {
                    fn less(_: void, l: Skill, r: Skill) bool {
                        return std.mem.lessThan(u8, l.name, r.name);
                    }
                }.less);
            },
            .paths => |paths| {
                if (paths.len == 0 or paths.len > 32) return error.InvalidPath;
                for (paths) |path| try s.pathScopes(root, path);
            },
        }
        return .{ .instructions = s.sources.items, .skills = s.skills.items, .diagnostics = s.issues.items };
    }

    fn pathScopes(s: *Scan, root: Text, path: Text) !void {
        const target = try s.canonical(try s.e.resolve(s.a, path));
        if (s.parent(target)) |dir| try s.ancestors(root, dir);
    }

    fn join(s: *Scan, base: Text, name: Text) !Text {
        return env.join(s.a, s.e.fs.path_style, base, name);
    }
    fn parent(s: *Scan, path: Text) ?Text {
        return if (s.e.fs.path_style == .windows) std.fs.path.dirnameWindows(path) else std.fs.path.dirnamePosix(path);
    }
    // Resolve the longest existing prefix, including symlinks to other subtrees.
    fn canonical(s: *Scan, path: Text) !Text {
        var buf: [4096]u8 = undefined;
        var prefix = path;
        for (0..65) |_| {
            const real = s.e.fs.realpath(s.e.fs.context, s.io, prefix, &buf) catch |err| switch (err) {
                error.FileNotFound => {
                    prefix = s.parent(prefix) orelse return err;
                    continue;
                },
                else => return err,
            };
            if (prefix.len == path.len) return s.a.dupe(u8, real);
            const parts = &[_]Text{ real, std.mem.trimStart(u8, path[prefix.len..], if (s.e.fs.path_style == .windows) "/\\" else "/") };
            return if (s.e.fs.path_style == .windows) std.fs.path.resolveAllocWindows(s.a, parts) else std.fs.path.resolveAllocPosix(s.a, parts);
        }
        return error.TooDeep;
    }
    fn ancestors(s: *Scan, root: Text, target: Text) !void {
        var chain: [65]Text = undefined;
        var n: usize = 0;
        var dir = target;
        while (true) {
            if (n == chain.len) return error.TooDeep;
            chain[n] = dir;
            n += 1;
            if (eql(u8, dir, root)) break;
            dir = s.parent(dir) orelse return;
        }
        while (n != 0) {
            n -= 1;
            try s.instruction(chain[n]);
        }
    }
    fn instruction(s: *Scan, dir: Text) !void {
        const path = try s.join(dir, "AGENTS.md");
        for (s.sources.items) |item| if (eql(u8, item.path, path)) return;
        if (s.sources.items.len >= 128) return error.TooManySources;
        const data: ?Text = s.e.fs.readAll(s.io, s.a, path, @min(128 * 1024, s.remaining)) catch |err| switch (err) {
            error.FileNotFound => null,
            else => return err,
        };
        if (data) |bytes| {
            if (!std.unicode.utf8ValidateSlice(bytes)) return error.InvalidInstructions;
            s.remaining -= bytes.len;
        }
        try s.sources.append(s.a, .{ .path = path, .content = data });
    }

    fn index(s: *Scan, dir: Text) !void {
        for ([_]Text{ ".octoii", ".agents" }) |name| {
            const base = try s.join(try s.join(dir, name), "skills");
            try s.walk(base, 0);
        }
    }
    fn walk(s: *Scan, base: Text, depth: usize) anyerror!void {
        const reader = s.e.fs.openDir(s.io, s.a, base) catch |err| switch (err) {
            error.FileNotFound => return,
            else => return err,
        };
        defer reader.close(s.io);
        var dirs: std.ArrayList(Text) = .empty;
        while (try reader.next(s.io)) |entry| {
            s.visits += 1;
            if (s.visits > 1024) return error.TooManySkills;
            if (entry.kind != .directory or entry.name.len == 0 or entry.name[0] == '.') continue;
            if (std.mem.findAny(u8, entry.name, "/\\") != null) return error.InvalidPath;
            try dirs.append(s.a, try s.join(base, entry.name));
        }
        std.mem.sort(Text, dirs.items, {}, struct {
            fn less(_: void, l: Text, r: Text) bool {
                return std.mem.lessThan(u8, l, r);
            }
        }.less);
        for (dirs.items) |dir| {
            const path = try s.join(dir, "SKILL.md");
            const file = s.e.fs.openFile(s.io, s.a, path) catch |err| switch (err) {
                error.FileNotFound => {
                    if (depth < 3) try s.walk(dir, depth + 1) else try s.issues.append(s.a, dir);
                    continue;
                },
                else => return err,
            };
            defer file.close(s.io);
            var buf: [8192]u8 = undefined;
            const skill = metadata(buf[0..try file.read(s.io, 0, &buf)], path) orelse {
                try s.issues.append(s.a, path);
                continue;
            };
            for (s.skills.items) |prior| {
                if (eql(u8, skill.name, prior.name)) {
                    if (!eql(u8, prior.path, path)) try s.issues.append(s.a, path);
                    break;
                }
            } else {
                const bytes = skill.name.len + skill.description.len + path.len;
                if (s.skills.items.len >= 256 or bytes > s.remaining) return error.TooManySkills;
                s.remaining -= bytes;
                try s.skills.append(s.a, .{ .path = path, .name = try s.a.dupe(u8, skill.name), .description = try s.a.dupe(u8, skill.description) });
            }
        }
    }
};

// Read only scalar name and description fields from bounded front matter.
fn metadata(bytes: Text, path: Text) ?Skill {
    var lines = std.mem.splitScalar(u8, bytes, '\n');
    if (!eql(u8, std.mem.trimEnd(u8, lines.next() orelse return null, "\r"), "---")) return null;
    var name: Text = "";
    var description: Text = "";
    while (lines.next()) |line| {
        const text = std.mem.trimEnd(u8, line, " \r\t");
        if (eql(u8, text, "---")) {
            if (name.len == 0 or name.len > 128 or description.len == 0 or description.len > 2048 or
                !std.unicode.utf8ValidateSlice(name) or !std.unicode.utf8ValidateSlice(description)) return null;
            return .{ .name = name, .description = description, .path = path };
        }
        const i = std.mem.findScalar(u8, text, ':') orelse continue;
        var value = std.mem.trim(u8, text[i + 1 ..], " \t");
        if (value.len >= 2 and (value[0] == '"' or value[0] == '\'') and value[value.len - 1] == value[0]) value = value[1 .. value.len - 1];
        if (eql(u8, text[0..i], "name")) name = value;
        if (eql(u8, text[0..i], "description")) description = value;
    }
    return null;
}

test "fuzz bounded skill front matter" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var buf: [1024]u8 = undefined;
            @memcpy(buf[0..4], "---\n");
            const n = smith.slice(buf[4..]);
            if (metadata(buf[0 .. n + 4], "SKILL.md")) |entry| {
                try std.testing.expect(entry.name.len > 0 and entry.description.len > 0);
                try std.testing.expect(std.unicode.utf8ValidateSlice(entry.description));
            }
        }
    }.check, .{});
}
