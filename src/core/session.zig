//! RFC-0002 §1.2: `Session` lifecycle (`active | archived | deleted`),
//! `home_node`, `FsScope`, and optimistic CAS (`expected_rev`).

const std = @import("std");
const ids = @import("ids.zig");
const kernel_error = @import("error.zig");
const fs_scope_mod = @import("fs_scope.zig");

pub const SessionStatus = enum(u8) {
    active = 0,
    archived = 1,
    deleted = 2,

    pub fn asStr(self: SessionStatus) []const u8 {
        return switch (self) {
            .active => "active",
            .archived => "archived",
            .deleted => "deleted",
        };
    }

    pub fn fromStr(s: []const u8) ?SessionStatus {
        if (std.mem.eql(u8, s, "active")) return .active;
        if (std.mem.eql(u8, s, "archived")) return .archived;
        if (std.mem.eql(u8, s, "deleted")) return .deleted;
        return null;
    }

    pub fn format(self: SessionStatus, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.writeAll(self.asStr());
    }
};

/// Persistent context container bound to one authoritative `home_node` and multi-mount `FsScope`.
pub const Session = struct {
    id: ids.SessionId,
    home_node: ids.NodeId,
    title: []const u8 = "",
    tags: []const []const u8 = &.{},
    status: SessionStatus = .active,
    fs_scope: fs_scope_mod.FsScope = .{},
    /// Monotonically increasing revision for optimistic CAS updates (never wall-clock based).
    rev: u64 = 1,
    /// Opaque extension metadata (e.g. logical Tab/SplitTree layout JSON/CBOR).
    metadata: []const u8 = &.{},
    created_ms: u64,
    updated_ms: u64,

    pub fn open(
        gpa: std.mem.Allocator,
        id: ids.SessionId,
        home_node: ids.NodeId,
        fs_scope: fs_scope_mod.FsScope,
        now_ms: u64,
    ) std.mem.Allocator.Error!Session {
        const cloned_scope = try fs_scope.clone(gpa);
        return .{
            .id = id,
            .home_node = home_node,
            .title = &.{},
            .tags = &.{},
            .status = .active,
            .fs_scope = cloned_scope,
            .rev = 1,
            .metadata = &.{},
            .created_ms = now_ms,
            .updated_ms = now_ms,
        };
    }

    pub fn deinit(self: *Session, gpa: std.mem.Allocator) void {
        if (self.title.len > 0) gpa.free(self.title);
        freeTags(gpa, self.tags);
        self.fs_scope.deinit(gpa);
        if (self.metadata.len > 0) gpa.free(self.metadata);
        self.* = undefined;
    }

    pub fn clone(self: Session, gpa: std.mem.Allocator) std.mem.Allocator.Error!Session {
        const title_dup = if (self.title.len > 0) try gpa.dupe(u8, self.title) else &[_]u8{};
        errdefer if (title_dup.len > 0) gpa.free(title_dup);

        const tags_dup = try dupeTags(gpa, self.tags);
        errdefer freeTags(gpa, tags_dup);

        var scope_dup = try self.fs_scope.clone(gpa);
        errdefer scope_dup.deinit(gpa);

        const meta_dup = if (self.metadata.len > 0) try gpa.dupe(u8, self.metadata) else &[_]u8{};
        errdefer if (meta_dup.len > 0) gpa.free(meta_dup);

        return .{
            .id = self.id,
            .home_node = self.home_node,
            .title = title_dup,
            .tags = tags_dup,
            .status = self.status,
            .fs_scope = scope_dup,
            .rev = self.rev,
            .metadata = meta_dup,
            .created_ms = self.created_ms,
            .updated_ms = self.updated_ms,
        };
    }

    pub fn setTitleAndTags(
        self: *Session,
        gpa: std.mem.Allocator,
        title: []const u8,
        tags: []const []const u8,
    ) std.mem.Allocator.Error!void {
        const new_title = if (title.len > 0) try gpa.dupe(u8, title) else &[_]u8{};
        errdefer if (new_title.len > 0) gpa.free(new_title);

        const new_tags = try dupeTags(gpa, tags);
        if (self.title.len > 0) gpa.free(self.title);
        freeTags(gpa, self.tags);
        self.title = new_title;
        self.tags = new_tags;
    }

    /// Optimistic CAS update of opaque Ring 3 metadata.
    pub fn updateMetadata(
        self: *Session,
        gpa: std.mem.Allocator,
        expected_rev: u64,
        metadata: []const u8,
        now_ms: u64,
    ) (kernel_error.Error || std.mem.Allocator.Error)!u64 {
        try self.ensureNotDeleted();
        if (self.rev != expected_rev) return error.ErevConflict;

        const next_rev = std.math.add(u64, self.rev, 1) catch return error.ErevConflict;
        const new_meta = if (metadata.len > 0) try gpa.dupe(u8, metadata) else &[_]u8{};
        if (self.metadata.len > 0) gpa.free(self.metadata);
        self.metadata = new_meta;
        self.rev = next_rev;
        self.updated_ms = now_ms;
        return self.rev;
    }

    /// Optimistic CAS update of the Session's `FsScope`.
    pub fn updateFsScope(
        self: *Session,
        gpa: std.mem.Allocator,
        expected_rev: u64,
        fs_scope: fs_scope_mod.FsScope,
        now_ms: u64,
    ) (kernel_error.Error || std.mem.Allocator.Error)!u64 {
        try self.ensureNotDeleted();
        if (self.rev != expected_rev) return error.ErevConflict;

        const next_rev = std.math.add(u64, self.rev, 1) catch return error.ErevConflict;
        const new_scope = try fs_scope.clone(gpa);
        self.fs_scope.deinit(gpa);
        self.fs_scope = new_scope;
        self.rev = next_rev;
        self.updated_ms = now_ms;
        return self.rev;
    }

    pub fn archive(self: *Session, now_ms: u64) kernel_error.Error!void {
        try self.ensureNotDeleted();
        if (self.status != .archived) {
            self.rev = std.math.add(u64, self.rev, 1) catch return error.ErevConflict;
            self.status = .archived;
            self.updated_ms = now_ms;
        }
    }

    pub fn reopen(self: *Session, now_ms: u64) kernel_error.Error!void {
        try self.ensureNotDeleted();
        if (self.status != .active) {
            self.rev = std.math.add(u64, self.rev, 1) catch return error.ErevConflict;
            self.status = .active;
            self.updated_ms = now_ms;
        }
    }

    /// Irreversibly transitions the session to `deleted` (tombstone).
    pub fn delete(self: *Session, now_ms: u64) void {
        if (self.status != .deleted) {
            self.status = .deleted;
            self.rev +|= 1;
            self.updated_ms = now_ms;
        }
    }

    fn ensureNotDeleted(self: *const Session) kernel_error.Error!void {
        if (self.status == .deleted) return error.Enoent;
    }
};

fn dupeTags(gpa: std.mem.Allocator, tags: []const []const u8) std.mem.Allocator.Error![]const []const u8 {
    if (tags.len == 0) return &.{};
    const out = try gpa.alloc([]const u8, tags.len);
    var initialized: usize = 0;
    errdefer {
        for (out[0..initialized]) |t| gpa.free(t);
        gpa.free(out);
    }
    for (tags, 0..) |tag, i| {
        out[i] = try gpa.dupe(u8, tag);
        initialized += 1;
    }
    return out;
}

fn freeTags(gpa: std.mem.Allocator, tags: []const []const u8) void {
    if (tags.len == 0) return;
    for (tags) |t| gpa.free(t);
    gpa.free(tags);
}

test "Session CAS updates and lifecycle transitions enforce invariants" {
    const gpa = std.testing.allocator;

    var scope = try fs_scope_mod.FsScope.empty(gpa, "/tmp");
    defer scope.deinit(gpa);

    var sess = try Session.open(
        gpa,
        ids.SessionId.fromBytes(@splat(7)),
        ids.NodeId.fromBytes(@splat(9)),
        scope,
        100,
    );
    defer sess.deinit(gpa);

    try sess.setTitleAndTags(gpa, "main-session", &.{ "zig", "kernel" });
    var cloned = try sess.clone(gpa);
    defer cloned.deinit(gpa);
    try std.testing.expectEqualStrings("main-session", cloned.title);
    try std.testing.expectEqual(@as(usize, 2), cloned.tags.len);
    try std.testing.expectEqualStrings("main-session", sess.title);
    try std.testing.expectEqual(@as(usize, 2), sess.tags.len);
    try std.testing.expectEqual(SessionStatus.active, sess.status);
    try std.testing.expectEqual(@as(u64, 1), sess.rev);

    const rev2 = try sess.updateMetadata(gpa, 1, "{}", 200);
    try std.testing.expectEqual(@as(u64, 2), rev2);
    try std.testing.expectError(error.ErevConflict, sess.updateMetadata(gpa, 1, "stale", 250));

    var next_scope = try fs_scope_mod.FsScope.init(gpa, "/workspace", &.{
        .{ .path = "/workspace", .device = 1, .inode = 42, .mode = .read_write },
    });
    defer next_scope.deinit(gpa);
    const rev3 = try sess.updateFsScope(gpa, 2, next_scope, 260);
    try std.testing.expectEqual(@as(u64, 3), rev3);
    try std.testing.expectEqualStrings("/workspace", sess.fs_scope.cwd);

    try sess.archive(300);
    try std.testing.expectEqual(SessionStatus.archived, sess.status);
    try sess.reopen(400);
    try std.testing.expectEqual(SessionStatus.active, sess.status);
    sess.delete(500);
    try std.testing.expectEqual(SessionStatus.deleted, sess.status);
    try std.testing.expectError(error.Enoent, sess.reopen(600));
    try std.testing.expectError(error.Enoent, sess.updateMetadata(gpa, sess.rev, "x", 700));
}
