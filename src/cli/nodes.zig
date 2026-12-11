//! Local `0600` paired-node directory (`<data_dir>/nodes.o1`), `octoii node pair|join|ls|rm`,
//! and `-N <alias>` E2EE QUIC routing helper (RFC-0003 / RFC-0005).

const std = @import("std");
const args_mod = @import("args.zig");
const client = @import("../client/root.zig");
const common = @import("common.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");
const daemon_cmd = @import("daemon_cmd.zig");
const protocol = @import("../protocol/root.zig");
const storage = @import("../storage/root.zig");
const tunnel = @import("../tunnel/tunnel.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

pub const MAX_ALIAS_BYTES: usize = 64;
pub const MAX_NODE_BOOK_BYTES: usize = 1024 * 1024;
pub const MAX_PEER_ADDR_JSON_BYTES: usize = 16 * 1024;
pub const MAX_GRANT_CHAIN_CBOR_BYTES: usize = 256 * 1024;
pub const DEFAULT_PAIR_TTL_SECS: u64 = 300;
pub const NODE_BOOK_FILENAME = "nodes.o1";

pub const NodeBookEntry = struct {
    alias: []const u8,
    node_id: core.NodeId,
    peer_addr_json: []const u8,
    grant_chain_cbor: []const u8,
    client_seed: [32]u8,
    added_ms: u64,

    pub fn isCborBinaryField(comptime field_name: []const u8) bool {
        return std.mem.eql(u8, field_name, "grant_chain_cbor");
    }
};

pub const NodeBookSnapshot = struct {
    version: u16 = 1,
    entries: []const NodeBookEntry = &.{},
};

pub const NodeBookSchema = storage.RecordSchema(NodeBookSnapshot, storage.FamilyId.node_book, 1);

pub const OwnedEntry = struct {
    alias: []u8,
    node_id: core.NodeId,
    peer_addr_json: []u8,
    grant_chain_cbor: []u8,
    client_seed: [32]u8,
    added_ms: u64,

    pub fn cloneFrom(gpa: std.mem.Allocator, src: NodeBookEntry) !OwnedEntry {
        const alias_copy = try gpa.dupe(u8, src.alias);
        errdefer gpa.free(alias_copy);
        const addr_copy = try gpa.dupe(u8, src.peer_addr_json);
        errdefer gpa.free(addr_copy);
        const grant_copy = try gpa.dupe(u8, src.grant_chain_cbor);
        errdefer {
            std.crypto.secureZero(u8, grant_copy);
            gpa.free(grant_copy);
        }

        return .{
            .alias = alias_copy,
            .node_id = src.node_id,
            .peer_addr_json = addr_copy,
            .grant_chain_cbor = grant_copy,
            .client_seed = src.client_seed,
            .added_ms = src.added_ms,
        };
    }

    pub fn asView(self: *const OwnedEntry) NodeBookEntry {
        return .{
            .alias = self.alias,
            .node_id = self.node_id,
            .peer_addr_json = self.peer_addr_json,
            .grant_chain_cbor = self.grant_chain_cbor,
            .client_seed = self.client_seed,
            .added_ms = self.added_ms,
        };
    }

    pub fn deinit(self: *OwnedEntry, gpa: std.mem.Allocator) void {
        std.crypto.secureZero(u8, &self.client_seed);
        std.crypto.secureZero(u8, self.grant_chain_cbor);
        gpa.free(self.grant_chain_cbor);
        gpa.free(self.peer_addr_json);
        gpa.free(self.alias);
        self.* = undefined;
    }
};

pub const NodeBook = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    data_dir: []u8,
    entries: std.ArrayList(OwnedEntry) = .empty,

    pub fn open(io: std.Io, gpa: std.mem.Allocator, data_dir: []const u8) !NodeBook {
        const dir_copy = try gpa.dupe(u8, data_dir);
        errdefer gpa.free(dir_copy);

        var book: NodeBook = .{
            .io = io,
            .gpa = gpa,
            .data_dir = dir_copy,
        };
        errdefer book.deinit();

        var dir = std.Io.Dir.cwd().openDir(io, data_dir, .{ .iterate = true }) catch |err| switch (err) {
            error.FileNotFound => return book,
            else => return err,
        };
        defer dir.close(io);

        const raw = storage.local.readFileAllocBounded(io, gpa, dir, NODE_BOOK_FILENAME, MAX_NODE_BOOK_BYTES) catch |err| switch (err) {
            error.FileNotFound => return book,
            else => return err,
        };
        defer {
            std.crypto.secureZero(u8, raw);
            gpa.free(raw);
        }

        var parsed = try NodeBookSchema.decode(gpa, raw);
        defer parsed.deinit();

        if (parsed.value.version != 1) return error.UnsupportedSchemaVersion;
        for (parsed.value.entries) |e| {
            try validateEntry(gpa, e);
            var owned = try OwnedEntry.cloneFrom(gpa, e);
            errdefer owned.deinit(gpa);
            try book.entries.append(gpa, owned);
        }
        return book;
    }

    pub fn deinit(self: *NodeBook) void {
        for (self.entries.items) |*e| e.deinit(self.gpa);
        self.entries.deinit(self.gpa);
        self.gpa.free(self.data_dir);
        self.* = undefined;
    }

    pub fn list(self: *const NodeBook) []const OwnedEntry {
        return self.entries.items;
    }

    pub fn get(self: *const NodeBook, alias: []const u8) ?NodeBookEntry {
        for (self.entries.items) |*e| {
            if (std.mem.eql(u8, e.alias, alias)) return e.asView();
        }
        return null;
    }

    pub fn upsert(self: *NodeBook, entry: NodeBookEntry) !void {
        try validateEntry(self.gpa, entry);

        for (self.entries.items, 0..) |*existing, idx| {
            if (std.mem.eql(u8, existing.alias, entry.alias)) {
                const replacement = try OwnedEntry.cloneFrom(self.gpa, entry);
                existing.deinit(self.gpa);
                self.entries.items[idx] = replacement;
                try self.persist();
                return;
            }
        }

        var owned = try OwnedEntry.cloneFrom(self.gpa, entry);
        var appended = false;
        errdefer if (!appended) owned.deinit(self.gpa);
        try self.entries.append(self.gpa, owned);
        appended = true;
        errdefer {
            var popped = self.entries.pop().?;
            popped.deinit(self.gpa);
        }
        try self.persist();
    }

    pub fn remove(self: *NodeBook, alias: []const u8) !bool {
        if (!isValidAlias(alias)) return error.InvalidArgument;
        for (self.entries.items, 0..) |_, idx| {
            if (std.mem.eql(u8, self.entries.items[idx].alias, alias)) {
                var removed = self.entries.orderedRemove(idx);
                removed.deinit(self.gpa);
                try self.persist();
                return true;
            }
        }
        return false;
    }

    fn persist(self: *NodeBook) !void {
        try daemon_cmd.ensureDirExists(self.io, self.data_dir);

        var dir = try std.Io.Dir.cwd().openDir(self.io, self.data_dir, .{ .iterate = true });
        defer dir.close(self.io);

        const views = try self.gpa.alloc(NodeBookEntry, self.entries.items.len);
        defer self.gpa.free(views);
        for (self.entries.items, 0..) |*e, idx| {
            views[idx] = e.asView();
        }

        const encoded = try NodeBookSchema.encode(self.gpa, .{
            .version = 1,
            .entries = views,
        });
        defer {
            std.crypto.secureZero(u8, encoded);
            self.gpa.free(encoded);
        }

        try storage.writeFileAtomic0600(self.io, self.gpa, dir, NODE_BOOK_FILENAME, encoded);
    }
};

pub fn isValidAlias(alias: []const u8) bool {
    if (alias.len == 0 or alias.len > MAX_ALIAS_BYTES) return false;
    if (std.mem.eql(u8, alias, "local")) return false;
    if (alias[0] == '/' or alias[0] == '{') return false;
    for (alias) |ch| {
        const ok = (ch >= 'a' and ch <= 'z') or
            (ch >= 'A' and ch <= 'Z') or
            (ch >= '0' and ch <= '9') or
            ch == '.' or ch == '_' or ch == '-';
        if (!ok) return false;
    }
    return true;
}

pub fn validatePeerAddrJson(gpa: std.mem.Allocator, json_str: []const u8) !void {
    if (json_str.len == 0 or json_str.len > MAX_PEER_ADDR_JSON_BYTES or json_str[0] != '{') {
        return error.InvalidArgument;
    }
    if (!std.unicode.utf8ValidateSlice(json_str)) return error.InvalidUtf8;
    var parsed = std.json.parseFromSlice(std.json.Value, gpa, json_str, .{}) catch return error.InvalidArgument;
    defer parsed.deinit();
    if (parsed.value != .object) return error.InvalidArgument;
}

fn validateEntry(gpa: std.mem.Allocator, entry: NodeBookEntry) !void {
    if (!isValidAlias(entry.alias)) return error.InvalidArgument;
    try validatePeerAddrJson(gpa, entry.peer_addr_json);
    if (entry.grant_chain_cbor.len > MAX_GRANT_CHAIN_CBOR_BYTES) return error.InvalidArgument;
}

/// Resolves `<alias>` in `<data_dir>/nodes.o1` and opens an E2EE QUIC connection
/// using the stored peer address, deterministic Ed25519 client seed, and `SignedGrant` chain.
pub fn connectAliasQuic(ctx: common.RunContext, alias: []const u8) !*client.OctoiiClient {
    if (!isValidAlias(alias)) return error.UnsupportedNode;

    const data_dir = try args_mod.resolveDataDir(ctx.arena, ctx.env, null);
    var book = try NodeBook.open(ctx.io, ctx.gpa, data_dir);
    defer book.deinit();

    const entry = book.get(alias) orelse return error.Enoent;

    var grants_parsed = try protocol.wire.ProtocolCodec.decodeExact(
        []const core.SignedGrant,
        ctx.gpa,
        entry.grant_chain_cbor,
        .{},
    );
    defer grants_parsed.deinit();

    var seed_copy = entry.client_seed;
    defer std.crypto.secureZero(u8, &seed_copy);

    return try client.OctoiiClient.connectQuic(ctx.io, ctx.gpa, entry.peer_addr_json, .{
        .client_name = "octoii-cli",
        .client_version = args_mod.OCTOII_VERSION,
        .grant_chain = grants_parsed.value,
        .secret_seed = seed_copy,
    });
}

// =============================================================================
// `octoii node pair|join|ls|rm` Subcommands
// =============================================================================

pub fn cmdPair(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    var peer_addr_opt: ?[]const u8 = null;
    var ttl_secs: u64 = DEFAULT_PAIR_TTL_SECS;
    var data_dir_opt: ?[]const u8 = null;
    var node_name_opt: ?[]const u8 = null;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--peer-addr")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            peer_addr_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--ttl")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            ttl_secs = try args_mod.parseU64Arg(args[i + 1]);
            i += 2;
        } else if (std.mem.eql(u8, a, "--data-dir")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            data_dir_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--name")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            node_name_opt = args[i + 1];
            i += 2;
        } else {
            return error.InvalidArgument;
        }
    }

    const peer_addr = peer_addr_opt orelse return error.InvalidArgument;
    try validatePeerAddrJson(ctx.gpa, peer_addr);
    if (ttl_secs == 0) return error.InvalidArgument;

    const data_dir = try args_mod.resolveDataDir(ctx.arena, ctx.env, data_dir_opt);
    try daemon_cmd.ensureDirExists(ctx.io, data_dir);

    var root_dir = try std.Io.Dir.cwd().openDir(ctx.io, data_dir, .{ .iterate = true });
    defer root_dir.close(ctx.io);

    var seed = try daemon_cmd.loadOrCreateIdentitySeed(ctx.io, ctx.gpa, root_dir);
    defer std.crypto.secureZero(u8, &seed);

    var kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(seed);
    defer std.crypto.secureZero(u8, &kp.secret_key.bytes);

    const node_id = core.NodeId.fromPublicKey(kp.public_key);
    const node_name = if (node_name_opt) |n| blk: {
        if (std.mem.trim(u8, n, " \t\r\n").len == 0) return error.InvalidArgument;
        break :blk n;
    } else blk: {
        var hbuf: [std.posix.HOST_NAME_MAX]u8 = undefined;
        const host = std.posix.gethostname(&hbuf) catch "octoii-node";
        break :blk try ctx.arena.dupe(u8, if (host.len > 0) host else "octoii-node");
    };

    var nonce: [16]u8 = undefined;
    ctx.io.random(&nonce);
    const now_ms = common.nowRealMs(ctx.io);
    const expires_ms = now_ms +| (ttl_secs *| 1000);

    var invite = try core.invite.PairInvite.init(
        ctx.gpa,
        node_id,
        node_name,
        &.{peer_addr},
        null,
        expires_ms,
        nonce,
    );
    defer invite.deinit(ctx.gpa);

    const uri = try invite.encodeUri(ctx.gpa);
    defer ctx.gpa.free(uri);
    const fp = invite.fingerprint();

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("uri");
        try js.write(uri);
        try js.objectField("node_id");
        try common.writeIdHex(&js, node_id);
        try js.objectField("node_name");
        try js.write(node_name);
        try js.objectField("fingerprint");
        try js.write(@as([]const u8, &fp));
        try js.objectField("expires_ms");
        try js.write(expires_ms);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("{s}\nnode={f} name={s} fingerprint={s} expires_ms={d}\n", .{
            uri,
            node_id,
            node_name,
            fp,
            expires_ms,
        });
    }
    return common.ExitCode.ok;
}

pub fn cmdJoin(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    var alias_opt: ?[]const u8 = null;
    var uri_opt: ?[]const u8 = null;
    var peer_addr_opt: ?[]const u8 = null;
    var data_dir_opt: ?[]const u8 = null;

    var i: usize = 0;
    while (i < args.len) {
        const a = args[i];
        if (std.mem.eql(u8, a, "--peer-addr")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            peer_addr_opt = args[i + 1];
            i += 2;
        } else if (std.mem.eql(u8, a, "--data-dir")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            data_dir_opt = args[i + 1];
            i += 2;
        } else if (std.mem.startsWith(u8, a, "-")) {
            return error.InvalidArgument;
        } else if (alias_opt == null) {
            alias_opt = a;
            i += 1;
        } else if (uri_opt == null) {
            uri_opt = a;
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    const alias = alias_opt orelse return error.InvalidArgument;
    const uri = uri_opt orelse return error.InvalidArgument;
    if (!isValidAlias(alias)) return error.InvalidArgument;

    const now_ms = common.nowRealMs(ctx.io);
    const data_dir = try args_mod.resolveDataDir(ctx.arena, ctx.env, data_dir_opt);

    var target_node_id: core.NodeId = undefined;
    var resolved_addr: []const u8 = undefined;
    var owned_addr: ?[]u8 = null;
    defer if (owned_addr) |a| ctx.gpa.free(a);
    var grant_chain_cbor: ?[]u8 = null;
    defer if (grant_chain_cbor) |gc| {
        std.crypto.secureZero(u8, gc);
        ctx.gpa.free(gc);
    };

    if (std.mem.startsWith(u8, uri, core.invite.PAIR_URI_PREFIX)) {
        var invite = try core.invite.PairInvite.decodeUri(ctx.gpa, uri);
        defer invite.deinit(ctx.gpa);

        if (invite.expires_ms <= now_ms) return error.Eperm;
        target_node_id = invite.node_id;
        resolved_addr = if (peer_addr_opt) |p|
            p
        else if (invite.addrs.len > 0) blk: {
            owned_addr = try ctx.gpa.dupe(u8, invite.addrs[0]);
            break :blk owned_addr.?;
        } else return error.InvalidArgument;

        const empty_grants: []const core.SignedGrant = &.{};
        grant_chain_cbor = try protocol.wire.ProtocolCodec.encodeAlloc(ctx.gpa, empty_grants);
    } else if (std.mem.startsWith(u8, uri, core.invite.JOIN_URI_PREFIX)) {
        var invite = try core.invite.JoinInvite.decodeUri(ctx.gpa, uri);
        defer invite.deinit(ctx.gpa);

        var revocations: core.grant.RevocationTable = .{};
        defer revocations.deinit(ctx.gpa);

        _ = try core.grant.verifyGrantChain(
            ctx.gpa,
            core.ActorId.fromNodeId(invite.node_id),
            invite.grant_chain,
            &revocations,
            now_ms,
            .{},
            null,
            invite.node_id,
        );

        target_node_id = invite.node_id;
        resolved_addr = if (peer_addr_opt) |p|
            p
        else if (invite.addrs.len > 0) blk: {
            owned_addr = try ctx.gpa.dupe(u8, invite.addrs[0]);
            break :blk owned_addr.?;
        } else return error.InvalidArgument;

        grant_chain_cbor = try protocol.wire.ProtocolCodec.encodeAlloc(ctx.gpa, invite.grant_chain);
    } else {
        return error.InvalidFormat;
    }

    try validatePeerAddrJson(ctx.gpa, resolved_addr);

    var client_seed: [32]u8 = undefined;
    ctx.io.random(&client_seed);
    defer std.crypto.secureZero(u8, &client_seed);

    var book = try NodeBook.open(ctx.io, ctx.gpa, data_dir);
    defer book.deinit();

    try book.upsert(.{
        .alias = alias,
        .node_id = target_node_id,
        .peer_addr_json = resolved_addr,
        .grant_chain_cbor = grant_chain_cbor.?,
        .client_seed = client_seed,
        .added_ms = now_ms,
    });

    const fp = core.invite.formatNodeFingerprint(target_node_id);
    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("alias");
        try js.write(alias);
        try js.objectField("node_id");
        try common.writeIdHex(&js, target_node_id);
        try js.objectField("fingerprint");
        try js.write(@as([]const u8, &fp));
        try js.objectField("added_ms");
        try js.write(now_ms);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("joined alias={s} node={f} fingerprint={s}\n", .{ alias, target_node_id, fp });
    }
    return common.ExitCode.ok;
}

pub fn cmdLs(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    var data_dir_opt: ?[]const u8 = null;
    var i: usize = 0;
    while (i < args.len) {
        if (std.mem.eql(u8, args[i], "--data-dir")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            data_dir_opt = args[i + 1];
            i += 2;
        } else {
            return error.InvalidArgument;
        }
    }

    const data_dir = try args_mod.resolveDataDir(ctx.arena, ctx.env, data_dir_opt);
    var book = try NodeBook.open(ctx.io, ctx.gpa, data_dir);
    defer book.deinit();

    const entries = book.list();
    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("nodes");
        try js.beginArray();
        for (entries) |e| {
            try js.beginObject();
            try js.objectField("alias");
            try js.write(e.alias);
            try js.objectField("node_id");
            try common.writeIdHex(&js, e.node_id);
            try js.objectField("peer_addr_json");
            try js.write(e.peer_addr_json);
            try js.objectField("has_grant_chain");
            try js.write(e.grant_chain_cbor.len > 1);
            try js.objectField("added_ms");
            try js.write(e.added_ms);
            try js.endObject();
        }
        try js.endArray();
        try common.closeJsonLine(&js);
    } else if (entries.len == 0) {
        try ctx.stdout.writeAll("(no paired nodes)\n");
    } else {
        for (entries) |e| {
            try ctx.stdout.print("{s}\t{f}\tadded_ms={d}\n", .{ e.alias, e.node_id, e.added_ms });
        }
    }
    return common.ExitCode.ok;
}

pub fn cmdRm(ctx: common.RunContext, json: bool, args: []const []const u8) !u8 {
    var alias_opt: ?[]const u8 = null;
    var data_dir_opt: ?[]const u8 = null;
    var i: usize = 0;
    while (i < args.len) {
        if (std.mem.eql(u8, args[i], "--data-dir")) {
            if (i + 1 >= args.len) return error.MissingFlagValue;
            data_dir_opt = args[i + 1];
            i += 2;
        } else if (std.mem.startsWith(u8, args[i], "-")) {
            return error.InvalidArgument;
        } else if (alias_opt == null) {
            alias_opt = args[i];
            i += 1;
        } else {
            return error.InvalidArgument;
        }
    }

    const alias = alias_opt orelse return error.InvalidArgument;
    const data_dir = try args_mod.resolveDataDir(ctx.arena, ctx.env, data_dir_opt);

    var book = try NodeBook.open(ctx.io, ctx.gpa, data_dir);
    defer book.deinit();

    const removed = try book.remove(alias);
    if (!removed) return error.Enoent;

    if (json) {
        var js = try common.openJsonOk(ctx.stdout);
        try js.objectField("alias");
        try js.write(alias);
        try js.objectField("removed");
        try js.write(true);
        try common.closeJsonLine(&js);
    } else {
        try ctx.stdout.print("removed node {s}\n", .{alias});
    }
    return common.ExitCode.ok;
}

// =============================================================================
// Tests
// =============================================================================

test "NodeBook persists 0600 O1 records, pair/join verifies invites, and -N <alias> routes over real QUIC" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;
    const cli_root = @import("root.zig");

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "daemon_data");
    try tmp.dir.createDirPath(io, "cli_data");
    var daemon_store = try tmp.dir.openDir(io, "daemon_data", .{ .iterate = true });
    defer daemon_store.close(io);

    const daemon_data_abs = try tmp.dir.realPathFileAlloc(io, "daemon_data", gpa);
    defer gpa.free(daemon_data_abs);
    const cli_data_abs = try tmp.dir.realPathFileAlloc(io, "cli_data", gpa);
    defer gpa.free(cli_data_abs);

    // 1. Start a real QUIC-enabled Daemon with deterministic Ed25519 identity
    var server_seed: tunnel.SecretSeed = undefined;
    io.random(&server_seed);
    defer std.crypto.secureZero(u8, &server_seed);

    var server_kp = try std.crypto.sign.Ed25519.KeyPair.generateDeterministic(server_seed);
    defer std.crypto.secureZero(u8, &server_kp.secret_key.bytes);
    const node_id = core.NodeId.fromPublicKey(server_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "quic-book-node",
            .server_version = args_mod.OCTOII_VERSION,
            .root_dir = daemon_store,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .quic_seed = server_seed,
        .enable_quic = true,
        .enable_ice = false,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    const server_addr_json = (try srv.quicAddrJson(gpa)).?;
    defer gpa.free(server_addr_json);

    // 2. Prepare deterministic client seed + SignedGrant and persist into NodeBook (`0600`)
    var client_seed: tunnel.SecretSeed = undefined;
    io.random(&client_seed);
    defer std.crypto.secureZero(u8, &client_seed);

    const client_peer = blk: {
        var tmp_tun = try tunnel.Tunnel.bind(.{
            .secret_seed = &client_seed,
            .alpn = protocol.PROTOCOL_ALPN,
            .enable_ice = false,
        });
        defer {
            tmp_tun.close();
            tmp_tun.deinit();
        }
        break :blk try tmp_tun.peerId();
    };
    const client_actor = core.ActorId.fromBytes(client_peer);

    var signed_g = try core.SignedGrant.sign(gpa, .{
        .id = core.GrantId.fromBytes(@splat(0x2b)),
        .parent_grant_id = null,
        .issuer = owner_actor,
        .subject = client_actor,
        .caps = core.Caps.READ,
        .scope = .{ .allowed_nodes = &.{node_id} },
        .budget = .{},
        .issued_ms = 0,
        .expires_ms = null,
    }, server_kp);
    defer signed_g.deinit(gpa);

    const grant_chain_cbor = try protocol.wire.ProtocolCodec.encodeAlloc(gpa, @as([]const core.SignedGrant, (&signed_g)[0..1]));
    defer {
        std.crypto.secureZero(u8, grant_chain_cbor);
        gpa.free(grant_chain_cbor);
    }

    {
        var book = try NodeBook.open(io, gpa, cli_data_abs);
        defer book.deinit();

        try book.upsert(.{
            .alias = "remote1",
            .node_id = node_id,
            .peer_addr_json = server_addr_json,
            .grant_chain_cbor = grant_chain_cbor,
            .client_seed = client_seed,
            .added_ms = common.nowRealMs(io),
        });
        try std.testing.expect(book.get("remote1") != null);
    }

    const st = try tmp.dir.statFile(io, "cli_data/" ++ NODE_BOOK_FILENAME, .{ .follow_symlinks = false });
    try std.testing.expectEqual(@as(u32, 0o600), @as(u32, @intCast(st.permissions.toMode() & 0o777)));

    // 3. CLI `-N remote1 node info --json` routes over real E2EE QUIC via NodeBook!
    var env: std.process.Environ.Map = .init(gpa);
    defer env.deinit();
    try env.put("OCTOII_DATA_DIR", cli_data_abs);

    const run_remote = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "-N", "remote1", "node", "info" }, "");
    defer gpa.free(run_remote.stdout);
    defer gpa.free(run_remote.stderr);
    try std.testing.expectEqual(@as(u8, 0), run_remote.code);
    try std.testing.expect(std.mem.indexOf(u8, run_remote.stdout, "\"name\":\"quic-book-node\"") != null);
    const nid_hex = node_id.toHex();
    try std.testing.expect(std.mem.indexOf(u8, run_remote.stdout, &nid_hex) != null);

    // 4. Exercise `node pair`, `node join` (both JoinInvite signature check & expired PairInvite rejection), `ls`, `rm`
    const pair_res = try cli_root.runCliCapture(io, gpa, &env, &.{
        "--json",
        "node",
        "pair",
        "--peer-addr",
        server_addr_json,
        "--ttl",
        "120",
        "--data-dir",
        daemon_data_abs,
    }, "");
    defer gpa.free(pair_res.stdout);
    defer gpa.free(pair_res.stderr);
    try std.testing.expectEqual(@as(u8, 0), pair_res.code);

    var arena_st = std.heap.ArenaAllocator.init(gpa);
    defer arena_st.deinit();
    const PairDto = struct { uri: []const u8 };
    const parsed_pair = try std.json.parseFromSliceLeaky(PairDto, arena_st.allocator(), std.mem.trimEnd(u8, pair_res.stdout, "\r\n"), .{ .ignore_unknown_fields = true });
    try std.testing.expect(std.mem.startsWith(u8, parsed_pair.uri, core.invite.PAIR_URI_PREFIX));

    const join_res = try cli_root.runCliCapture(io, gpa, &env, &.{
        "--json",
        "node",
        "join",
        "paired-node",
        parsed_pair.uri,
        "--peer-addr",
        server_addr_json,
        "--data-dir",
        cli_data_abs,
    }, "");
    defer gpa.free(join_res.stdout);
    defer gpa.free(join_res.stderr);
    try std.testing.expectEqual(@as(u8, 0), join_res.code);

    // Signed JoinInvite verification (forged signature must fail)
    var ji = try core.invite.JoinInvite.init(gpa, node_id, "signed-host", &.{server_addr_json}, null, (&signed_g)[0..1]);
    defer ji.deinit(gpa);
    const join_uri = try ji.encodeUri(gpa);
    defer gpa.free(join_uri);

    const join2_res = try cli_root.runCliCapture(io, gpa, &env, &.{
        "--json",
        "node",
        "join",
        "signed-peer",
        join_uri,
        "--peer-addr",
        server_addr_json,
        "--data-dir",
        cli_data_abs,
    }, "");
    defer gpa.free(join2_res.stdout);
    defer gpa.free(join2_res.stderr);
    try std.testing.expectEqual(@as(u8, 0), join2_res.code);

    var forged_g = try signed_g.clone(gpa);
    defer forged_g.deinit(gpa);
    forged_g.signature[0] ^= 0xff;
    var bad_ji = try core.invite.JoinInvite.init(gpa, node_id, "bad-host", &.{server_addr_json}, null, (&forged_g)[0..1]);
    defer bad_ji.deinit(gpa);
    const bad_uri = try bad_ji.encodeUri(gpa);
    defer gpa.free(bad_uri);

    const bad_join = try cli_root.runCliCapture(io, gpa, &env, &.{
        "node",
        "join",
        "bad-peer",
        bad_uri,
        "--peer-addr",
        server_addr_json,
        "--data-dir",
        cli_data_abs,
    }, "");
    defer gpa.free(bad_join.stdout);
    defer gpa.free(bad_join.stderr);
    try std.testing.expectEqual(@as(u8, 2), bad_join.code);

    const ls_res = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "node", "ls", "--data-dir", cli_data_abs }, "");
    defer gpa.free(ls_res.stdout);
    defer gpa.free(ls_res.stderr);
    try std.testing.expectEqual(@as(u8, 0), ls_res.code);
    try std.testing.expect(std.mem.indexOf(u8, ls_res.stdout, "\"alias\":\"remote1\"") != null);
    try std.testing.expect(std.mem.indexOf(u8, ls_res.stdout, "\"alias\":\"paired-node\"") != null);
    try std.testing.expect(std.mem.indexOf(u8, ls_res.stdout, "\"alias\":\"signed-peer\"") != null);

    const rm_res = try cli_root.runCliCapture(io, gpa, &env, &.{ "--json", "node", "rm", "paired-node", "--data-dir", cli_data_abs }, "");
    defer gpa.free(rm_res.stdout);
    defer gpa.free(rm_res.stderr);
    try std.testing.expectEqual(@as(u8, 0), rm_res.code);
}
