//! RFC-0002 §1.2 & §1.3: Multi-mount `FsScope` with pure path normalization and monotonic attenuation.

const std = @import("std");
const AccessMode = @import("access.zig").AccessMode;
const kernel_error = @import("error.zig");

/// Monotonic mount permission (`read_only < read_write`).
pub const MountMode = enum(u8) {
    read_only = 0,
    read_write = 1,

    pub fn asStr(self: MountMode) []const u8 {
        return switch (self) {
            .read_only => "read_only",
            .read_write => "read_write",
        };
    }

    pub fn fromStr(s: []const u8) ?MountMode {
        if (std.mem.eql(u8, s, "read_only")) return .read_only;
        if (std.mem.eql(u8, s, "read_write")) return .read_write;
        return null;
    }

    pub fn isAtMost(self: MountMode, ceiling: MountMode) bool {
        return @backingInt(self) <= @backingInt(ceiling);
    }

    pub fn min(a: MountMode, b: MountMode) MountMode {
        return if (@backingInt(a) <= @backingInt(b)) a else b;
    }

    pub fn format(self: MountMode, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll(self.asStr());
    }
};

/// Host-verified directory mount bound to a normalized path and `(device, inode)` identity.
pub const VerifiedMount = struct {
    path: []const u8,
    device: u64,
    inode: u64,
    mode: MountMode,

    pub fn init(
        gpa: std.mem.Allocator,
        path: []const u8,
        device: u64,
        inode: u64,
        mode: MountMode,
    ) (kernel_error.Error || std.mem.Allocator.Error)!VerifiedMount {
        const normalized = try normalizeAbsolute(gpa, path);
        return .{
            .path = normalized,
            .device = device,
            .inode = inode,
            .mode = mode,
        };
    }

    pub fn clone(self: VerifiedMount, gpa: std.mem.Allocator) std.mem.Allocator.Error!VerifiedMount {
        return .{
            .path = try gpa.dupe(u8, self.path),
            .device = self.device,
            .inode = self.inode,
            .mode = self.mode,
        };
    }

    pub fn deinit(self: VerifiedMount, gpa: std.mem.Allocator) void {
        gpa.free(self.path);
    }

    pub fn eql(a: VerifiedMount, b: VerifiedMount) bool {
        return a.device == b.device and
            a.inode == b.inode and
            a.mode == b.mode and
            std.mem.eql(u8, a.path, b.path);
    }
};

/// Multi-directory filesystem boundary shared by `Session` and attenuated per `Proc`.
pub const FsScope = struct {
    cwd: []const u8 = "",
    mounts: []VerifiedMount = &.{},

    pub const empty_default: FsScope = .{};

    pub fn empty(
        gpa: std.mem.Allocator,
        cwd: []const u8,
    ) (kernel_error.Error || std.mem.Allocator.Error)!FsScope {
        const norm_cwd = if (cwd.len == 0)
            try gpa.dupe(u8, "")
        else
            try normalizeAbsolute(gpa, cwd);
        return .{
            .cwd = norm_cwd,
            .mounts = &.{},
        };
    }

    pub fn init(
        gpa: std.mem.Allocator,
        cwd: []const u8,
        mounts: []const VerifiedMount,
    ) (kernel_error.Error || std.mem.Allocator.Error)!FsScope {
        const norm_cwd = if (cwd.len == 0)
            try gpa.dupe(u8, "")
        else
            try normalizeAbsolute(gpa, cwd);
        errdefer gpa.free(norm_cwd);

        const out_mounts = try gpa.alloc(VerifiedMount, mounts.len);
        var initialized: usize = 0;
        errdefer {
            for (out_mounts[0..initialized]) |m| m.deinit(gpa);
            gpa.free(out_mounts);
        }

        for (mounts, 0..) |m, i| {
            out_mounts[i] = try VerifiedMount.init(gpa, m.path, m.device, m.inode, m.mode);
            initialized += 1;
        }

        return .{
            .cwd = norm_cwd,
            .mounts = out_mounts,
        };
    }

    pub fn clone(self: FsScope, gpa: std.mem.Allocator) std.mem.Allocator.Error!FsScope {
        const cwd_copy = try gpa.dupe(u8, self.cwd);
        errdefer gpa.free(cwd_copy);

        const mounts_copy = try gpa.alloc(VerifiedMount, self.mounts.len);
        var initialized: usize = 0;
        errdefer {
            for (mounts_copy[0..initialized]) |m| m.deinit(gpa);
            gpa.free(mounts_copy);
        }

        for (self.mounts, 0..) |m, i| {
            mounts_copy[i] = try m.clone(gpa);
            initialized += 1;
        }

        return .{
            .cwd = cwd_copy,
            .mounts = mounts_copy,
        };
    }

    pub fn deinit(self: *FsScope, gpa: std.mem.Allocator) void {
        gpa.free(self.cwd);
        for (self.mounts) |m| m.deinit(gpa);
        if (self.mounts.len > 0) gpa.free(self.mounts);
        self.* = .{};
    }

    pub fn eql(a: FsScope, b: FsScope) bool {
        if (!std.mem.eql(u8, a.cwd, b.cwd)) return false;
        if (a.mounts.len != b.mounts.len) return false;
        for (a.mounts, b.mounts) |ma, mb| {
            if (!ma.eql(mb)) return false;
        }
        return true;
    }

    /// Monotonically attenuates `requested` against `self` and `access_mode`:
    /// - Every requested mount MUST lie under an existing parent mount.
    /// - Mode may only stay equal or narrow (`read_write -> read_only`); escalation returns `error.Eperm`.
    /// - `AccessMode.read_only` forces every resulting mount to `read_only`.
    /// - `requested.cwd` (when non-empty) must be covered by at least one resulting mount if `self` has mounts.
    pub fn attenuate(
        self: FsScope,
        gpa: std.mem.Allocator,
        requested: FsScope,
        access_mode: AccessMode,
    ) (kernel_error.Error || std.mem.Allocator.Error)!FsScope {
        const out_mounts = try gpa.alloc(VerifiedMount, requested.mounts.len);
        var initialized: usize = 0;
        errdefer {
            for (out_mounts[0..initialized]) |m| m.deinit(gpa);
            if (out_mounts.len > 0) gpa.free(out_mounts);
        }

        for (requested.mounts, 0..) |child, i| {
            const child_path = try normalizeAbsolute(gpa, child.path);
            errdefer gpa.free(child_path);

            const parent = self.bestCoveringMount(child_path) orelse return error.Eperm;
            if (!child.mode.isAtMost(parent.mode)) return error.Eperm;

            const effective_mode: MountMode = if (access_mode == .read_only)
                .read_only
            else
                MountMode.min(child.mode, parent.mode);

            out_mounts[i] = .{
                .path = child_path,
                .device = child.device,
                .inode = child.inode,
                .mode = effective_mode,
            };
            initialized += 1;
        }

        const out_cwd = if (requested.cwd.len == 0)
            try gpa.dupe(u8, self.cwd)
        else blk: {
            const norm_cwd = try normalizeAbsolute(gpa, requested.cwd);
            errdefer gpa.free(norm_cwd);
            if (out_mounts.len > 0) {
                var covered = false;
                for (out_mounts) |m| {
                    if (pathCovers(m.path, norm_cwd)) {
                        covered = true;
                        break;
                    }
                }
                if (!covered) return error.Eperm;
            } else if (self.mounts.len > 0) {
                if (self.bestCoveringMount(norm_cwd) == null) return error.Eperm;
            }
            break :blk norm_cwd;
        };

        return .{
            .cwd = out_cwd,
            .mounts = out_mounts,
        };
    }

    /// Pure zero-allocation monotonic subset check: returns `true` iff `self` is monotonically
    /// equal to or narrower than `parent` (all paths must already be valid normalized absolute paths).
    pub fn isSubsetOf(self: FsScope, parent: FsScope) bool {
        for (self.mounts) |child| {
            if (!isValidNormalizedAbsolute(child.path)) return false;
            const p = parent.bestCoveringMount(child.path) orelse return false;
            if (!child.mode.isAtMost(p.mode)) return false;
        }
        if (self.cwd.len > 0) {
            if (!isValidNormalizedAbsolute(self.cwd)) return false;
            if (self.mounts.len > 0) {
                if (self.bestCoveringMount(self.cwd) == null) return false;
            } else if (parent.mounts.len > 0) {
                if (parent.bestCoveringMount(self.cwd) == null) return false;
            } else if (parent.cwd.len > 0) {
                if (!isValidNormalizedAbsolute(parent.cwd) or !pathCovers(parent.cwd, self.cwd)) return false;
            }
        }
        return true;
    }

    pub fn clampAccessMode(
        self: FsScope,
        gpa: std.mem.Allocator,
        access_mode: AccessMode,
    ) std.mem.Allocator.Error!FsScope {
        var cloned = try self.clone(gpa);
        cloned.clampAccessModeInPlace(access_mode);
        return cloned;
    }

    pub fn clampAccessModeInPlace(self: *FsScope, access_mode: AccessMode) void {
        if (access_mode == .read_only) {
            for (self.mounts) |*m| {
                m.mode = .read_only;
            }
        }
    }

    /// Verifies that `target_path` lies within `self`'s mounted directories and satisfies
    /// the requested read/write permission.
    pub fn checkPath(
        self: FsScope,
        gpa: std.mem.Allocator,
        target_path: []const u8,
        write: bool,
    ) (kernel_error.Error || std.mem.Allocator.Error)!*const VerifiedMount {
        const normalized = try normalizeAbsolute(gpa, target_path);
        defer gpa.free(normalized);
        return try self.checkNormalizedPath(normalized, write);
    }

    /// Zero-allocation path check when `normalized_path` is already normalized.
    pub fn checkNormalizedPath(
        self: FsScope,
        normalized_path: []const u8,
        write: bool,
    ) kernel_error.Error!*const VerifiedMount {
        if (!isValidNormalizedAbsolute(normalized_path)) return error.Eperm;
        const mount = self.bestCoveringMount(normalized_path) orelse return error.Eperm;
        if (write and mount.mode != .read_write) return error.Eperm;
        return mount;
    }

    /// Picks the most specific (longest-prefix) mount covering `normalized_path`.
    pub fn bestCoveringMount(self: FsScope, normalized_path: []const u8) ?*const VerifiedMount {
        var best: ?*const VerifiedMount = null;
        for (self.mounts) |*m| {
            if (!isValidNormalizedAbsolute(m.path)) continue;
            if (pathCovers(m.path, normalized_path)) {
                if (best == null or m.path.len > best.?.path.len) {
                    best = m;
                }
            }
        }
        return best;
    }
};

/// Returns `true` if `target` lies inside or equals `mount_root` on a path component boundary.
/// Both paths must be normalized absolute paths (no trailing slash unless `"/"`).
pub fn pathCovers(mount_root: []const u8, target: []const u8) bool {
    if (mount_root.len == 0 or target.len == 0) return false;
    if (mount_root[0] != '/' or target[0] != '/') return false;
    if (std.mem.eql(u8, mount_root, "/")) return true;
    if (target.len < mount_root.len) return false;
    if (!std.mem.startsWith(u8, target, mount_root)) return false;
    return target.len == mount_root.len or target[mount_root.len] == '/';
}

/// Checks in O(n) with zero allocations whether `path` is already a canonical normalized
/// absolute POSIX path (starts with `/`, no NUL, no `//`, no `.`, no `..`, no trailing `/`).
pub fn isValidNormalizedAbsolute(path: []const u8) bool {
    if (path.len == 0 or path[0] != '/') return false;
    if (std.mem.indexOfScalar(u8, path, 0) != null) return false;
    if (path.len == 1) return true;
    if (path[path.len - 1] == '/') return false;

    var it = std.mem.splitScalar(u8, path[1..], '/');
    while (it.next()) |seg| {
        if (seg.len == 0) return false;
        if (std.mem.eql(u8, seg, ".") or std.mem.eql(u8, seg, "..")) return false;
    }
    return true;
}

/// Lexically validates and normalizes an absolute path, rejecting relative paths, NUL bytes,
/// and `..` traversal components with `error.Eperm`.
pub fn normalizeAbsolute(
    gpa: std.mem.Allocator,
    path: []const u8,
) (kernel_error.Error || std.mem.Allocator.Error)![]u8 {
    if (path.len == 0 or path[0] != '/') return error.Eperm;
    if (std.mem.indexOfScalar(u8, path, 0) != null) return error.Eperm;

    var out: std.ArrayList(u8) = .empty;
    errdefer out.deinit(gpa);

    var it = std.mem.splitScalar(u8, path[1..], '/');
    while (it.next()) |seg| {
        if (seg.len == 0 or std.mem.eql(u8, seg, ".")) continue;
        if (std.mem.eql(u8, seg, "..")) return error.Eperm;
        try out.append(gpa, '/');
        try out.appendSlice(gpa, seg);
    }

    if (out.items.len == 0) {
        try out.append(gpa, '/');
    }
    return try out.toOwnedSlice(gpa);
}

test "normalizeAbsolute normalizes slashes and dots while rejecting traversal and relative paths" {
    const gpa = std.testing.allocator;

    const cases = [_]struct { raw: []const u8, expected: []const u8 }{
        .{ .raw = "/", .expected = "/" },
        .{ .raw = "///./.", .expected = "/" },
        .{ .raw = "/workspace/app/", .expected = "/workspace/app" },
        .{ .raw = "/workspace//./app/./src//", .expected = "/workspace/app/src" },
    };
    for (cases) |c| {
        const norm = try normalizeAbsolute(gpa, c.raw);
        defer gpa.free(norm);
        try std.testing.expectEqualStrings(c.expected, norm);
        try std.testing.expect(isValidNormalizedAbsolute(norm));
    }

    try std.testing.expectError(error.Eperm, normalizeAbsolute(gpa, ""));
    try std.testing.expectError(error.Eperm, normalizeAbsolute(gpa, "relative/path"));
    try std.testing.expectError(error.Eperm, normalizeAbsolute(gpa, "/workspace/app/../../etc/passwd"));
    try std.testing.expectError(error.Eperm, normalizeAbsolute(gpa, "/workspace/..\x00/a"));
    try std.testing.expectError(error.Eperm, normalizeAbsolute(gpa, "/workspace/a\x00b"));
}

test "FsScope enforces monotonic attenuation, component boundary checks, and isSubsetOf" {
    const gpa = std.testing.allocator;

    var parent = try FsScope.init(gpa, "/workspace/app", &.{
        .{ .path = "/workspace/app", .device = 1, .inode = 10, .mode = .read_write },
        .{ .path = "/workspace/docs", .device = 1, .inode = 20, .mode = .read_only },
    });
    defer parent.deinit(gpa);

    // Sibling prefix "/workspace/app2" must NOT match "/workspace/app"
    try std.testing.expectError(error.Eperm, parent.checkPath(gpa, "/workspace/app2/secret", false));

    // Valid subdirectory narrowing + RW -> RO downgrade
    var child_req = try FsScope.init(gpa, "/workspace/app/src", &.{
        .{ .path = "/workspace/app/src", .device = 1, .inode = 11, .mode = .read_only },
        .{ .path = "/workspace/docs/rfc", .device = 1, .inode = 21, .mode = .read_only },
    });
    defer child_req.deinit(gpa);

    var child = try parent.attenuate(gpa, child_req, .auto);
    defer child.deinit(gpa);

    try std.testing.expect(child.isSubsetOf(parent));
    try std.testing.expect(!parent.isSubsetOf(child));
    _ = try child.checkPath(gpa, "/workspace/app/src/main.zig", false);
    try std.testing.expectError(error.Eperm, child.checkPath(gpa, "/workspace/app/src/main.zig", true));
    try std.testing.expectError(error.Eperm, child.checkPath(gpa, "/etc/passwd", false));

    // Escalating ReadOnly parent mount to ReadWrite -> Eperm
    var escalate = try FsScope.init(gpa, "/workspace/docs", &.{
        .{ .path = "/workspace/docs", .device = 1, .inode = 20, .mode = .read_write },
    });
    defer escalate.deinit(gpa);
    try std.testing.expectError(error.Eperm, parent.attenuate(gpa, escalate, .full));
    try std.testing.expect(!escalate.isSubsetOf(parent));

    // Escaping outside parent mounts -> Eperm
    var escape = try FsScope.init(gpa, "/tmp", &.{
        .{ .path = "/tmp", .device = 2, .inode = 1, .mode = .read_only },
    });
    defer escape.deinit(gpa);
    try std.testing.expectError(error.Eperm, parent.attenuate(gpa, escape, .full));
    try std.testing.expect(!escape.isSubsetOf(parent));

    // AccessMode.read_only forces every mount to read_only
    var clamped = try parent.clampAccessMode(gpa, .read_only);
    defer clamped.deinit(gpa);
    for (clamped.mounts) |m| {
        try std.testing.expectEqual(MountMode.read_only, m.mode);
    }
    try std.testing.expect(clamped.isSubsetOf(parent));
}
