//! Optional SKILL.md discovery extension. Disabled by default unless a host opts in.
const std = @import("std");
const core = @import("octoii_core");
const env = core.env;
const discovery = core.env_discovery;
const Allocator = std.mem.Allocator;
const eql = std.mem.eql;
const Text = []const u8;

pub const Skill = discovery.Skill;

/// Runs core instruction discovery and enriches initial results with SKILL.md metadata.
pub fn discover(e: env.ExecutionEnv, io: std.Io, a: Allocator, request: discovery.Request, timestamp: u64) !discovery.Discovery {
    var response = try discovery.discover(e, io, a, request, timestamp);
    try enrich(e, io, a, request, &response);
    return response;
}

/// Enriches an initial discovery response with SKILL.md metadata from project and user roots.
pub fn enrich(e: env.ExecutionEnv, io: std.Io, a: Allocator, request: discovery.Request, response: *discovery.Discovery) !void {
    if (request.query != .initial) return;
    const found = switch (response.result) {
        .found => |*materials| materials,
        .failed => return,
    };
    var used: usize = 0;
    for (found.instructions) |item| {
        if (item.content) |bytes| used +|= bytes.len;
    }
    var scan: Scan = .{
        .e = e,
        .io = io,
        .a = a,
        .remaining = 256 * 1024 -| used,
    };
    scan.run() catch |err| switch (err) {
        error.OutOfMemory, error.Canceled => return err,
        else => {
            response.result = .failed;
            return;
        },
    };
    found.skills = scan.skills.items;
    if (scan.issues.items.len != 0) {
        if (found.diagnostics.len == 0) {
            found.diagnostics = scan.issues.items;
        } else {
            found.diagnostics = try std.mem.concat(a, Text, &.{ found.diagnostics, scan.issues.items });
        }
    }
}

const Scan = struct {
    e: env.ExecutionEnv,
    io: std.Io,
    a: Allocator,
    skills: std.ArrayList(Skill) = .empty,
    issues: std.ArrayList(Text) = .empty,
    remaining: usize = 256 * 1024,
    visits: usize = 0,

    fn run(s: *Scan) !void {
        const root = try discovery.canonical(s.e, s.io, s.a, s.e.root orelse s.e.cwd);
        try s.index(root);
        if (s.e.home) |home| try s.index(home);
        std.mem.sort(Skill, s.skills.items, {}, struct {
            fn less(_: void, l: Skill, r: Skill) bool {
                return std.mem.lessThan(u8, l.name, r.name);
            }
        }.less);
    }

    fn join(s: *Scan, base: Text, name: Text) !Text {
        return env.join(s.a, s.e.fs.path_style, base, name);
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
