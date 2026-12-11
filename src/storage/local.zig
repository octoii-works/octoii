//! RFC-0002: Crash-safe local POSIX `0600` atomic store for sessions, revocations,
//! BLAKE3 content-addressed artifacts (verified on read), and monotonic append-only EventLog.
//!
//! All OS filesystem I/O takes explicit `io: std.Io`.

const std = @import("std");
const cbor = @import("../cbor/cbor.zig");
const core = @import("../core/root.zig");
const envelope = @import("envelope.zig");
const keys = @import("keys.zig");

pub const SessionEnvelope = envelope.RecordSchema(core.Session, envelope.FamilyId.session, 1);
pub const ArtifactMetaEnvelope = envelope.RecordSchema(core.ArtifactMeta, envelope.FamilyId.artifact_meta, 1);
pub const EventEnvelope = envelope.RecordSchema(core.KernelEvent, envelope.FamilyId.kernel_event, 1);

pub const RevocationSnapshot = struct {
    revoked_grants: []const core.GrantId,
    revoked_actors: []const core.ActorId,
};
pub const RevocationsEnvelope = envelope.RecordSchema(RevocationSnapshot, envelope.FamilyId.revocations, 1);

pub const StoreError = error{
    InvalidKey,
    NotFound,
    IntegrityViolation,
    NonMonotonicSeq,
    ArtifactTooLarge,
    SessionQuotaExceeded,
    CorruptRecord,
    IoError,
    OutOfMemory,
};

pub fn LoadedList(comptime T: type) type {
    return struct {
        arena: std.heap.ArenaAllocator,
        items: []T,

        pub fn deinit(self: *@This()) void {
            self.arena.deinit();
            self.* = undefined;
        }
    };
}

pub const LoadedArtifact = struct {
    arena: std.heap.ArenaAllocator,
    blob: core.ArtifactBlob,

    pub fn deinit(self: *LoadedArtifact) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

/// Atomically writes `data` to `rel_path` under `base_dir` via a same-directory temp file,
/// explicit `sync`, `0600` POSIX permissions, and atomic `rename`.
pub fn writeFileAtomic0600(
    io: std.Io,
    gpa: std.mem.Allocator,
    base_dir: std.Io.Dir,
    rel_path: []const u8,
    data: []const u8,
) !void {
    try keys.validateVolumeKey(rel_path);

    const slash_idx = std.mem.lastIndexOfScalar(u8, rel_path, '/');
    const parent_rel: ?[]const u8 = if (slash_idx) |idx| rel_path[0..idx] else null;
    if (parent_rel) |parent| {
        try base_dir.createDirPath(io, parent);
    }

    var rnd: [8]u8 = undefined;
    io.random(&rnd);
    const rnd_hex = std.fmt.bytesToHex(rnd, .lower);

    const tmp_rel = if (parent_rel) |parent|
        try std.fmt.allocPrint(gpa, "{s}/.octoii.tmp.{s}", .{ parent, rnd_hex })
    else
        try std.fmt.allocPrint(gpa, ".octoii.tmp.{s}", .{rnd_hex});
    defer gpa.free(tmp_rel);

    const perms_0600 = std.Io.File.Permissions.fromMode(0o600);
    var file = try base_dir.createFile(io, tmp_rel, .{
        .read = false,
        .truncate = true,
        .exclusive = true,
        .permissions = perms_0600,
    });
    errdefer base_dir.deleteFile(io, tmp_rel) catch {};

    var closed = false;
    errdefer if (!closed) file.close(io);

    try file.writeStreamingAll(io, data);
    // Ensure POSIX 0600 regardless of process umask before making the file visible.
    try file.setPermissions(io, perms_0600);
    try file.sync(io);
    file.close(io);
    closed = true;

    try base_dir.rename(tmp_rel, base_dir, rel_path, io);
}

pub fn readFileAllocBounded(
    io: std.Io,
    gpa: std.mem.Allocator,
    base_dir: std.Io.Dir,
    rel_path: []const u8,
    max_bytes: usize,
) ![]u8 {
    try keys.validateVolumeKey(rel_path);
    var file = try base_dir.openFile(io, rel_path, .{ .mode = .read_only });
    defer file.close(io);

    const st = try file.stat(io);
    if (st.size > max_bytes) return error.FileTooBig;

    const len: usize = @intCast(st.size);
    const buf = try gpa.alloc(u8, len);
    errdefer gpa.free(buf);

    var read_total: usize = 0;
    while (read_total < len) {
        const n = try file.readPositionalAll(io, buf[read_total..], read_total);
        if (n == 0) return error.UnexpectedEof;
        read_total += n;
    }
    return buf;
}

/// Persistent Ring 0 store rooted at `root_dir`.
pub const LocalStore = struct {
    gpa: std.mem.Allocator,
    root_dir: std.Io.Dir,
    last_event_seq: u64 = 0,

    pub fn init(io: std.Io, gpa: std.mem.Allocator, root_dir: std.Io.Dir) !LocalStore {
        var store: LocalStore = .{
            .gpa = gpa,
            .root_dir = root_dir,
            .last_event_seq = 0,
        };
        store.last_event_seq = try store.scanHighestEventSeq(io);
        return store;
    }

    pub fn saveSession(self: *const LocalStore, io: std.Io, sess: core.Session) !void {
        const key = try keys.sessionKey(self.gpa, sess.id);
        defer self.gpa.free(key);

        const encoded = try SessionEnvelope.encode(self.gpa, sess);
        defer self.gpa.free(encoded);

        try writeFileAtomic0600(io, self.gpa, self.root_dir, key, encoded);
    }

    pub fn loadSession(
        self: *const LocalStore,
        io: std.Io,
        session_id: core.SessionId,
    ) !cbor.serde.Parsed(core.Session) {
        const key = try keys.sessionKey(self.gpa, session_id);
        defer self.gpa.free(key);

        const raw = try readFileAllocBounded(io, self.gpa, self.root_dir, key, envelope.MAX_ENVELOPE_BYTES);
        defer self.gpa.free(raw);

        return try SessionEnvelope.decode(self.gpa, raw);
    }

    pub fn loadAllSessions(self: *const LocalStore, io: std.Io) !LoadedList(core.Session) {
        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        var list: std.ArrayList(core.Session) = .empty;
        var dir = self.root_dir.openDir(io, "ring0/v1/sessions", .{ .iterate = true }) catch |err| switch (err) {
            error.FileNotFound => return .{ .arena = arena_state, .items = &.{} },
            else => return err,
        };
        defer dir.close(io);

        var it = dir.iterate();
        while (try it.next(io)) |entry| {
            if (entry.kind != .file) continue;
            if (!std.mem.endsWith(u8, entry.name, ".o1")) continue;
            if (std.mem.startsWith(u8, entry.name, ".")) continue;

            const raw = try readFileAllocBounded(io, self.gpa, dir, entry.name, envelope.MAX_ENVELOPE_BYTES);
            defer self.gpa.free(raw);

            var parsed = try SessionEnvelope.decode(self.gpa, raw);
            defer parsed.deinit();

            try list.append(arena, try parsed.value.clone(arena));
        }

        return .{
            .arena = arena_state,
            .items = try list.toOwnedSlice(arena),
        };
    }

    pub fn saveRevocations(self: *const LocalStore, io: std.Io, table: *const core.RevocationTable) !void {
        var grants: std.ArrayList(core.GrantId) = .empty;
        defer grants.deinit(self.gpa);
        var git = table.revoked_grants.keyIterator();
        while (git.next()) |k| try grants.append(self.gpa, k.*);

        var actors: std.ArrayList(core.ActorId) = .empty;
        defer actors.deinit(self.gpa);
        var ait = table.revoked_actors.keyIterator();
        while (ait.next()) |k| try actors.append(self.gpa, k.*);

        std.mem.sort(core.GrantId, grants.items, {}, struct {
            fn lessThan(_: void, a: core.GrantId, b: core.GrantId) bool {
                return a.order(b) == .lt;
            }
        }.lessThan);
        std.mem.sort(core.ActorId, actors.items, {}, struct {
            fn lessThan(_: void, a: core.ActorId, b: core.ActorId) bool {
                return a.order(b) == .lt;
            }
        }.lessThan);

        const encoded = try RevocationsEnvelope.encode(self.gpa, .{
            .revoked_grants = grants.items,
            .revoked_actors = actors.items,
        });
        defer self.gpa.free(encoded);

        try writeFileAtomic0600(io, self.gpa, self.root_dir, keys.REVOCATIONS_KEY, encoded);
    }

    pub fn loadRevocations(self: *const LocalStore, io: std.Io) !core.RevocationTable {
        const raw = readFileAllocBounded(io, self.gpa, self.root_dir, keys.REVOCATIONS_KEY, envelope.MAX_ENVELOPE_BYTES) catch |err| switch (err) {
            error.FileNotFound => return .empty,
            else => return err,
        };
        defer self.gpa.free(raw);

        var parsed = try RevocationsEnvelope.decode(self.gpa, raw);
        defer parsed.deinit();

        var table: core.RevocationTable = .empty;
        errdefer table.deinit(self.gpa);
        for (parsed.value.revoked_grants) |gid| try table.revokeGrant(self.gpa, gid);
        for (parsed.value.revoked_actors) |aid| try table.revokeActor(self.gpa, aid);
        return table;
    }

    /// Stores a content-addressed artifact under `session_id` and returns its BLAKE3 hash hex `[64]u8`.
    pub fn putArtifact(
        self: *const LocalStore,
        io: std.Io,
        session_id: core.SessionId,
        mime: []const u8,
        name: ?[]const u8,
        bytes: []const u8,
        created_ms: u64,
    ) ![64]u8 {
        if (bytes.len > core.artifact.MAX_ARTIFACT_BYTES) return error.ArtifactTooLarge;

        const hash_hex = core.artifact.computeBlake3Hex(bytes);
        const blob_key = try keys.artifactBlobKey(self.gpa, session_id, &hash_hex);
        defer self.gpa.free(blob_key);
        const meta_key = try keys.artifactMetaKey(self.gpa, session_id, &hash_hex);
        defer self.gpa.free(meta_key);

        try writeFileAtomic0600(io, self.gpa, self.root_dir, blob_key, bytes);

        const meta: core.ArtifactMeta = .{
            .hash_hex = &hash_hex,
            .session_id = session_id,
            .size_bytes = bytes.len,
            .mime = mime,
            .name = name,
            .created_ms = created_ms,
        };
        const meta_bytes = try ArtifactMetaEnvelope.encode(self.gpa, meta);
        defer self.gpa.free(meta_bytes);
        try writeFileAtomic0600(io, self.gpa, self.root_dir, meta_key, meta_bytes);

        return hash_hex;
    }

    /// Loads an artifact and recomputes its BLAKE3 digest to reject silent disk corruption.
    pub fn getArtifact(
        self: *const LocalStore,
        io: std.Io,
        session_id: core.SessionId,
        hash_hex: []const u8,
    ) !LoadedArtifact {
        try core.artifact.validateArtifactHash(hash_hex);
        const blob_key = try keys.artifactBlobKey(self.gpa, session_id, hash_hex);
        defer self.gpa.free(blob_key);
        const meta_key = try keys.artifactMetaKey(self.gpa, session_id, hash_hex);
        defer self.gpa.free(meta_key);

        const meta_raw = try readFileAllocBounded(io, self.gpa, self.root_dir, meta_key, envelope.MAX_ENVELOPE_BYTES);
        defer self.gpa.free(meta_raw);

        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        var meta_parsed = try ArtifactMetaEnvelope.decode(self.gpa, meta_raw);
        defer meta_parsed.deinit();

        const blob_bytes = try readFileAllocBounded(io, arena, self.root_dir, blob_key, core.artifact.MAX_ARTIFACT_BYTES);
        if (meta_parsed.value.size_bytes != blob_bytes.len) return error.IntegrityViolation;
        if (!std.mem.eql(u8, meta_parsed.value.hash_hex, hash_hex)) return error.IntegrityViolation;

        const actual_hex = core.artifact.computeBlake3Hex(blob_bytes);
        if (!std.mem.eql(u8, &actual_hex, hash_hex)) return error.IntegrityViolation;

        const cloned_meta: core.ArtifactMeta = .{
            .hash_hex = try arena.dupe(u8, meta_parsed.value.hash_hex),
            .session_id = meta_parsed.value.session_id,
            .size_bytes = meta_parsed.value.size_bytes,
            .mime = try arena.dupe(u8, meta_parsed.value.mime),
            .name = if (meta_parsed.value.name) |n| try arena.dupe(u8, n) else null,
            .created_ms = meta_parsed.value.created_ms,
        };

        return .{
            .arena = arena_state,
            .blob = .{
                .meta = cloned_meta,
                .bytes = blob_bytes,
            },
        };
    }

    /// Scans `ring0/v1/artifacts/<session_id>/<hash>.meta.o1` to rebuild in-memory artifact metadata & quotas on restart.
    pub fn loadAllArtifacts(self: *const LocalStore, io: std.Io) !LoadedList(core.ArtifactMeta) {
        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        var list: std.ArrayList(core.ArtifactMeta) = .empty;
        var root_art = self.root_dir.openDir(io, "ring0/v1/artifacts", .{ .iterate = true }) catch |err| switch (err) {
            error.FileNotFound => return .{ .arena = arena_state, .items = &.{} },
            else => return err,
        };
        defer root_art.close(io);

        var sess_it = root_art.iterate();
        while (try sess_it.next(io)) |sess_entry| {
            if (sess_entry.kind != .directory) continue;
            if (std.mem.startsWith(u8, sess_entry.name, ".")) continue;

            var sdir = root_art.openDir(io, sess_entry.name, .{ .iterate = true }) catch continue;
            defer sdir.close(io);

            var art_it = sdir.iterate();
            while (try art_it.next(io)) |entry| {
                if (entry.kind != .file) continue;
                if (!std.mem.endsWith(u8, entry.name, ".meta.o1")) continue;
                if (std.mem.startsWith(u8, entry.name, ".")) continue;

                const raw = try readFileAllocBounded(io, self.gpa, sdir, entry.name, envelope.MAX_ENVELOPE_BYTES);
                defer self.gpa.free(raw);

                const meta = try ArtifactMetaEnvelope.decodeIntoArena(arena, raw);
                try core.artifact.validateArtifactHash(meta.hash_hex);
                try list.append(arena, meta);
            }
        }

        return .{
            .arena = arena_state,
            .items = try list.toOwnedSlice(arena),
        };
    }

    pub fn appendEvent(self: *LocalStore, io: std.Io, event: core.KernelEvent) !void {
        if (event.seq == 0 or event.seq <= self.last_event_seq) return error.NonMonotonicSeq;

        const key = try keys.eventKey(self.gpa, event.seq);
        defer self.gpa.free(key);

        const encoded = try EventEnvelope.encode(self.gpa, event);
        defer self.gpa.free(encoded);

        try writeFileAtomic0600(io, self.gpa, self.root_dir, key, encoded);
        self.last_event_seq = event.seq;
    }

    pub fn replayEvents(
        self: *const LocalStore,
        io: std.Io,
        after_seq: u64,
        session_filter: ?core.SessionId,
    ) !LoadedList(core.KernelEvent) {
        var arena_state = std.heap.ArenaAllocator.init(self.gpa);
        errdefer arena_state.deinit();
        const arena = arena_state.allocator();

        var dir = self.root_dir.openDir(io, "ring0/v1/events", .{ .iterate = true }) catch |err| switch (err) {
            error.FileNotFound => return .{ .arena = arena_state, .items = &.{} },
            else => return err,
        };
        defer dir.close(io);

        var seqs: std.ArrayList(struct { seq: u64, name: []u8 }) = .empty;
        defer {
            for (seqs.items) |it_item| self.gpa.free(it_item.name);
            seqs.deinit(self.gpa);
        }

        var it = dir.iterate();
        while (try it.next(io)) |entry| {
            if (entry.kind != .file) continue;
            if (parseEventFilenameSeq(entry.name)) |seq| {
                if (seq > after_seq) {
                    try seqs.append(self.gpa, .{
                        .seq = seq,
                        .name = try self.gpa.dupe(u8, entry.name),
                    });
                }
            }
        }

        std.mem.sort(@TypeOf(seqs.items[0]), seqs.items, {}, struct {
            fn lessThan(_: void, a: @TypeOf(seqs.items[0]), b: @TypeOf(seqs.items[0])) bool {
                return a.seq < b.seq;
            }
        }.lessThan);

        var events: std.ArrayList(core.KernelEvent) = .empty;
        for (seqs.items) |entry| {
            const raw = try readFileAllocBounded(io, self.gpa, dir, entry.name, envelope.MAX_ENVELOPE_BYTES);
            defer self.gpa.free(raw);

            const decoded = try EventEnvelope.decodeIntoArena(arena, raw);
            if (decoded.seq != entry.seq) return error.CorruptRecord;
            if (session_filter) |sid| {
                if (decoded.session_id == null or !decoded.session_id.?.eql(sid)) continue;
            }
            try events.append(arena, decoded);
        }

        return .{
            .arena = arena_state,
            .items = try events.toOwnedSlice(arena),
        };
    }

    fn scanHighestEventSeq(self: *const LocalStore, io: std.Io) !u64 {
        var dir = self.root_dir.openDir(io, "ring0/v1/events", .{ .iterate = true }) catch |err| switch (err) {
            error.FileNotFound => return 0,
            else => return err,
        };
        defer dir.close(io);

        var highest: u64 = 0;
        var it = dir.iterate();
        while (try it.next(io)) |entry| {
            if (entry.kind != .file) continue;
            if (parseEventFilenameSeq(entry.name)) |seq| {
                if (seq > highest) highest = seq;
            }
        }
        return highest;
    }
};

fn parseEventFilenameSeq(name: []const u8) ?u64 {
    if (!std.mem.endsWith(u8, name, ".o1") or name.len != 23) return null;
    if (std.mem.startsWith(u8, name, ".")) return null;
    return std.fmt.parseInt(u64, name[0..20], 10) catch null;
}

test "LocalStore persists sessions, revocations, artifacts (with BLAKE3 tamper detection), monotonic events, and 0600 permissions" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();

    var store = try LocalStore.init(io, gpa, tmp.dir);
    const sid = core.SessionId.fromBytes(@splat(0x11));
    const sid2 = core.SessionId.fromBytes(@splat(0x12));
    const nid = core.NodeId.fromBytes(@splat(0x22));
    const aid = core.ActorId.fromBytes(@splat(0x33));
    const gid = core.GrantId.fromBytes(@splat(0x44));
    const pid = core.ProcId.fromBytes(@splat(0x55));

    // Session persistence + 0600 permissions check
    var scope = try core.FsScope.init(gpa, "/workspace/demo", &.{.{
        .path = "/workspace/demo",
        .device = 1,
        .inode = 2,
        .mode = .read_write,
    }});
    defer scope.deinit(gpa);

    var sess = try core.Session.open(gpa, sid, nid, scope, 100);
    defer sess.deinit(gpa);
    try sess.setTitleAndTags(gpa, "alpha", &.{ "zig", "phase2" });
    _ = try sess.updateMetadata(gpa, 1, &.{ 0x00, 0xfe, 0x99 }, 150);

    try store.saveSession(io, sess);

    const sk = try keys.sessionKey(gpa, sid);
    defer gpa.free(sk);
    const st = try tmp.dir.statFile(io, sk, .{});
    if (std.Io.File.Permissions != void) {
        try std.testing.expectEqual(@as(u32, 0o600), @as(u32, @intCast(st.permissions.toMode() & 0o777)));
    }

    // RevocationTable persistence
    var rev = core.RevocationTable.empty;
    defer rev.deinit(gpa);
    try rev.revokeGrant(gpa, gid);
    try rev.revokeActor(gpa, aid);
    try store.saveRevocations(io, &rev);

    // Artifact persistence + read verification
    const payload = "hello blake3 verified artifact";
    const hash_hex = try store.putArtifact(io, sid, "text/plain", "note.txt", payload, 200);

    // EventLog monotonic append
    try store.appendEvent(io, .{
        .seq = 1,
        .timestamp_ms = 300,
        .actor = aid,
        .session_id = sid,
        .kind = .{ .session_updated = .{ .session_id = sid, .rev = 2, .status = .active } },
    });
    try store.appendEvent(io, .{
        .seq = 2,
        .timestamp_ms = 310,
        .actor = aid,
        .session_id = sid2,
        .kind = .{ .proc_started = .{ .instance = .{ .proc_id = pid, .instance_gen = 1 }, .session_id = sid2, .program = "zsh" } },
    });
    try std.testing.expectError(error.NonMonotonicSeq, store.appendEvent(io, .{
        .seq = 2,
        .timestamp_ms = 320,
        .actor = aid,
        .session_id = sid,
        .kind = .{ .session_updated = .{ .session_id = sid, .rev = 3, .status = .archived } },
    }));

    // Simulate daemon restart with a fresh LocalStore instance on the same directory
    const restarted = try LocalStore.init(io, gpa, tmp.dir);
    try std.testing.expectEqual(@as(u64, 2), restarted.last_event_seq);

    var loaded_sess = try restarted.loadSession(io, sid);
    defer loaded_sess.deinit();
    try std.testing.expect(loaded_sess.value.id.eql(sid));
    try std.testing.expectEqual(@as(u64, 2), loaded_sess.value.rev);
    try std.testing.expectEqualStrings("alpha", loaded_sess.value.title);
    try std.testing.expectEqualSlices(u8, &.{ 0x00, 0xfe, 0x99 }, loaded_sess.value.metadata);

    var all_sessions = try restarted.loadAllSessions(io);
    defer all_sessions.deinit();
    try std.testing.expectEqual(@as(usize, 1), all_sessions.items.len);
    try std.testing.expect(all_sessions.items[0].id.eql(sid));

    var all_artifacts = try restarted.loadAllArtifacts(io);
    defer all_artifacts.deinit();
    try std.testing.expectEqual(@as(usize, 1), all_artifacts.items.len);
    try std.testing.expectEqualStrings(&hash_hex, all_artifacts.items[0].hash_hex);

    var loaded_rev = try restarted.loadRevocations(io);
    defer loaded_rev.deinit(gpa);
    try std.testing.expect(loaded_rev.isGrantRevoked(gid));
    try std.testing.expect(loaded_rev.isActorRevoked(aid));

    var loaded_art = try restarted.getArtifact(io, sid, &hash_hex);
    defer loaded_art.deinit();
    try std.testing.expectEqualStrings(payload, loaded_art.blob.bytes);

    var filtered_events = try restarted.replayEvents(io, 0, sid2);
    defer filtered_events.deinit();
    try std.testing.expectEqual(@as(usize, 1), filtered_events.items.len);
    try std.testing.expectEqual(@as(u64, 2), filtered_events.items[0].seq);

    // Tamper blob on disk -> getArtifact must fail with error.IntegrityViolation!
    const blob_key = try keys.artifactBlobKey(gpa, sid, &hash_hex);
    defer gpa.free(blob_key);
    try writeFileAtomic0600(io, gpa, tmp.dir, blob_key, "hello CORRUPT verified artifact");
    try std.testing.expectError(error.IntegrityViolation, restarted.getArtifact(io, sid, &hash_hex));
}
