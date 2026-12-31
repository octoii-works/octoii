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
    remaining: usize = 256 * 1024,

    fn run(s: *Scan, req: Request) !Materials {
        const root = try canonical(s.e, s.io, s.a, s.e.root orelse s.e.cwd);
        switch (req.query) {
            .initial => {
                if (s.e.home) |home| try s.instruction(try s.join(home, ".octoii"));
                try s.instruction(root);
                try s.ancestors(root, try canonical(s.e, s.io, s.a, s.e.cwd));
                if (req.retained_paths.len > 128) return error.TooManySources;
                for (req.retained_paths) |path| try s.pathScopes(root, path);
            },
            .paths => |paths| {
                if (paths.len == 0 or paths.len > 32) return error.InvalidPath;
                for (paths) |path| try s.pathScopes(root, path);
            },
        }
        return .{ .instructions = s.sources.items };
    }

    fn pathScopes(s: *Scan, root: Text, path: Text) !void {
        const target = try canonical(s.e, s.io, s.a, try s.e.resolve(s.a, path));
        if (parent(s.e, target)) |dir| try s.ancestors(root, dir);
    }

    fn join(s: *Scan, base: Text, name: Text) !Text {
        return env.join(s.a, s.e.fs.path_style, base, name);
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
            dir = parent(s.e, dir) orelse return;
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
};

fn parent(e: env.ExecutionEnv, path: Text) ?Text {
    return if (e.fs.path_style == .windows) std.fs.path.dirnameWindows(path) else std.fs.path.dirnamePosix(path);
}

// Resolve the longest existing prefix, including symlinks to other subtrees.
pub fn canonical(e: env.ExecutionEnv, io: std.Io, a: Allocator, path: Text) !Text {
    var buf: [4096]u8 = undefined;
    var prefix = path;
    for (0..65) |_| {
        const real = e.fs.realpath(e.fs.context, io, prefix, &buf) catch |err| switch (err) {
            error.FileNotFound => {
                prefix = parent(e, prefix) orelse return err;
                continue;
            },
            else => return err,
        };
        if (prefix.len == path.len) return a.dupe(u8, real);
        const parts = &[_]Text{ real, std.mem.trimStart(u8, path[prefix.len..], if (e.fs.path_style == .windows) "/\\" else "/") };
        return if (e.fs.path_style == .windows) std.fs.path.resolveAllocWindows(a, parts) else std.fs.path.resolveAllocPosix(a, parts);
    }
    return error.TooDeep;
}
