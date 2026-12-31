//! Private credential files. All mutations read the latest document while
//! holding the same lock, including refresh-token rotation and logout.
const std = @import("std");
const oauth = @import("oauth.zig");
const wire = @import("octoii_core").wire;
const A = std.mem.Allocator;
const Io = std.Io;
const Text = []const u8;
const V = std.json.Value;
const eq = std.mem.eql;

pub const Record = struct {
    baseUrl: Text,
    binding: oauth.Config,
    tokenEndpoint: Text,
    oauth: oauth.Token,

    fn from(a: A, root: V, target: oauth.Target) !Record {
        const entry = root.object.get(target.id) orelse return error.MissingCredentials;
        if (entry != .object or !entry.object.contains("oauth")) return error.OAuthLoginRequired;
        const record = try std.json.parseFromValueLeaky(Record, a, entry, .{});
        if (!eq(u8, record.baseUrl, target.base) or !record.binding.same(target.config)) return error.EndpointMismatch;
        try target.validateEndpoint(record.tokenEndpoint);
        try record.oauth.validate();
        return record;
    }

    fn json(self: Record, a: A) !V {
        return std.json.parseFromSliceLeaky(V, a, try std.json.Stringify.valueAlloc(a, self, .{ .emit_null_optional_fields = false }), .{});
    }
};

pub const Store = struct {
    dir: Io.Dir,
    io: Io,

    fn file(mcp: bool) Text {
        return if (mcp) "mcp-auth.json" else "auth.json";
    }

    fn read(self: Store, a: A, mcp: bool) !V {
        const f = self.dir.openFile(self.io, file(mcp), .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return .{ .object = .empty },
            else => return err,
        };
        defer f.close(self.io);
        const stat = try f.stat(self.io);
        if (stat.kind != .file or stat.nlink != 1 or stat.permissions.toMode() & 0o077 != 0) return error.InsecureAuthFile;
        if (stat.size > 256 * 1024) return error.InvalidFile;
        const buf = try a.alloc(u8, @intCast(stat.size));
        if (try f.readPositionalAll(self.io, buf, 0) != buf.len) return error.ReadFailed;
        try wire.checkJsonBounds(a, buf, 256 * 1024, 8192);
        const root = try std.json.parseFromSliceLeaky(V, a, buf, .{});
        if (root != .object) return error.ExpectedObject;
        return root;
    }

    pub fn apiKey(self: Store, a: A, id: Text, base: Text) !?Text {
        const root = try self.read(a, false);
        const entry = root.object.get(id) orelse return null;
        if (entry != .object or entry.object.contains("oauth")) return error.InvalidCredentials;
        const record = try std.json.parseFromValueLeaky(struct { baseUrl: Text, apiKey: Text }, a, entry, .{});
        if (!eq(u8, record.baseUrl, base)) return error.EndpointMismatch;
        return record.apiKey;
    }

    fn lock(self: Store) !Io.File {
        return self.dir.createFile(self.io, "auth.lock", .{ .exclusive = true, .lock = .exclusive, .permissions = .fromMode(0o600) }) catch |err| switch (err) {
            error.PathAlreadyExists => try self.dir.openFile(self.io, "auth.lock", .{ .mode = .read_write, .lock = .exclusive, .follow_symlinks = false }),
            else => return err,
        };
    }

    fn write(self: Store, a: A, root: V, mcp: bool) !void {
        const io = self.io;
        const data = try std.json.Stringify.valueAlloc(a, root, .{});
        try wire.checkJsonBounds(a, data, 256 * 1024, 8192);
        var tmp = try self.dir.createFileAtomic(io, file(mcp), .{ .permissions = .fromMode(0o600), .replace = true });
        defer tmp.deinit(io);
        try tmp.file.writePositionalAll(io, data, 0);
        try tmp.file.sync(io);
        try tmp.replace(io);
        try @import("attachments.zig").syncDir(self.dir, io);
    }

    fn update(self: Store, a: A, id: Text, mcp: bool, value: ?V) !void {
        const held = try self.lock();
        defer held.close(self.io);
        var root = try self.read(a, mcp);
        if (value) |record| try root.object.put(a, id, record) else if (!root.object.orderedRemove(id)) return;
        try self.write(a, root, mcp);
    }

    pub fn logout(self: Store, a: A, id: Text, mcp: bool) !void {
        try self.update(a, id, mcp, null);
    }

    pub fn saveKey(self: Store, a: A, id: Text, base: Text, key: Text) !void {
        const credentials: @import("http.zig").Credentials = .{ .base_url = base, .api_key = key };
        try credentials.validate(base);
        var record: V = .{ .object = .empty };
        try record.object.put(a, "baseUrl", .{ .string = base });
        try record.object.put(a, "apiKey", .{ .string = key });
        try self.update(a, id, false, record);
    }

    pub fn save(self: Store, a: A, target: oauth.Target, endpoint: Text, token: oauth.Token) !void {
        try target.validateEndpoint(endpoint);
        try token.validate();
        const record: Record = .{ .baseUrl = target.base, .binding = target.config, .tokenEndpoint = endpoint, .oauth = token };
        try self.update(a, target.id, target.mcp, try record.json(a));
    }

    pub fn access(self: Store, a: A, target: oauth.Target, client: *std.http.Client) !Text {
        return (try self.resolve(a, target, oauth.Transport{ .client = client })).access;
    }

    /// Read-only check whether usable OAuth credentials exist locally without
    /// triggering any network refresh or file mutation.
    pub fn hasValidOAuth(self: Store, a: A, target: oauth.Target) bool {
        const root = self.read(a, target.mcp) catch return false;
        const record = Record.from(a, root, target) catch return false;
        return record.oauth.expires > self.now() or record.oauth.refresh != null;
    }

    fn now(self: Store) u64 {
        return @intCast(@max(0, Io.Clock.real.now(self.io).toMilliseconds()));
    }

    fn resolve(self: Store, a: A, target: oauth.Target, transport: anytype) !oauth.Token {
        const first = try Record.from(a, try self.read(a, target.mcp), target);
        if (first.oauth.due() > self.now()) return first.oauth;
        return self.refresh(a, target, transport);
    }

    fn refresh(self: Store, a: A, target: oauth.Target, transport: anytype) !oauth.Token {
        const held = try self.lock();
        defer held.close(self.io);
        var root = try self.read(a, target.mcp);
        var current = try Record.from(a, root, target);
        const timestamp = self.now();
        if (current.oauth.due() > timestamp) return current.oauth;
        if (current.oauth.refresh == null) return error.OAuthLoginRequired;
        // A refresh token can be single-use. Finish the bounded exchange
        // and its atomic publication even if the caller exits mid-rotation.
        try self.io.checkCancel();
        const protection = self.io.swapCancelProtection(.blocked);
        defer _ = self.io.swapCancelProtection(protection);
        current.oauth = current.oauth.renew(a, transport, target, current.tokenEndpoint, timestamp) catch |err| {
            if (err == error.OAuthLoginRequired) {
                current.oauth.refresh = null;
                current.oauth.refreshAfter = null;
                current.oauth.expires = 0;
                try root.object.put(a, target.id, try current.json(a));
                try self.write(a, root, target.mcp);
            }
            return err;
        };
        try root.object.put(a, target.id, try current.json(a));
        try self.write(a, root, target.mcp);
        if (current.oauth.expires <= self.now()) return error.OAuthLoginRequired;
        return current.oauth;
    }
};

/// One host worker watches the configured accounts, independently of model
/// turns and terminal activity. Targets are immutable until stop joins it.
pub const Refresh = struct {
    pub const Status = enum(u8) { idle, needs_auth, retrying };

    pub const Watch = struct {
        status: std.atomic.Value(Status) = .init(.idle),
        target: oauth.Target,
        enabled: std.atomic.Value(bool) = .init(true),
        retry_at: u64 = 0,
    };

    store: Store,
    watches: []Watch,
    changed: Io.Event = .unset,
    pending: ?Io.Future(void) = null,

    pub fn start(self: *Refresh, gpa: A) !void {
        if (self.watches.len == 0) return;
        self.pending = try self.store.io.concurrent(run, .{ self, gpa });
    }

    pub fn stop(self: *Refresh) void {
        if (self.pending) |*future| future.cancel(self.store.io);
        self.pending = null;
    }

    pub fn enableMcp(self: *Refresh, name: Text, enabled: bool) void {
        for (self.watches) |*w| if (w.target.mcp and eq(u8, w.target.id, name)) {
            w.enabled.store(enabled, .release);
            self.wake();
            return;
        };
    }

    pub fn status(self: *const Refresh, name: Text, mcp: bool) Status {
        for (self.watches) |*watch| {
            if (watch.target.mcp == mcp and eq(u8, name, watch.target.id)) return watch.status.load(.acquire);
        }
        return .idle;
    }

    pub fn wake(self: *Refresh) void {
        self.changed.set(self.store.io);
    }

    fn run(self: *Refresh, gpa: A) void {
        var client: std.http.Client = .{ .allocator = gpa, .io = self.store.io };
        defer client.deinit();
        self.loop(gpa, oauth.Transport{ .client = &client });
    }

    fn loop(self: *Refresh, gpa: A, transport: anytype) void {
        const io = self.store.io;
        while (true) {
            self.changed.reset();
            const next = self.scan(gpa, transport) catch return;
            const ms: i64 = @intCast(std.math.clamp(next -| self.store.now(), 100, 30000));
            self.changed.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(ms) } }) catch |err| switch (err) {
                error.Timeout => continue,
                error.Canceled => return,
            };
            for (self.watches) |*w| w.retry_at = 0;
        }
    }

    fn scan(self: *Refresh, gpa: A, transport: anytype) error{Canceled}!u64 {
        var arena = std.heap.ArenaAllocator.init(gpa);
        defer arena.deinit();
        const a = arena.allocator();
        var next = self.store.now() +| 30000;
        // Read each document once per scan. Re-read under lock only for a
        // due account so concurrent refresh, logout or replacement wins.
        for ([_]bool{ false, true }) |mcp| {
            var root: ?V = null;
            for (self.watches) |*watch| {
                try self.store.io.checkCancel();
                const target = watch.target;
                if (target.mcp != mcp or !watch.enabled.load(.acquire)) continue;
                if (watch.retry_at > self.store.now()) {
                    next = @min(next, watch.retry_at);
                    continue;
                }
                if (root == null) root = self.store.read(a, mcp) catch |err| switch (err) {
                    error.Canceled => return error.Canceled,
                    else => break,
                };
                const record = Record.from(a, root.?, target) catch {
                    watch.status.store(.needs_auth, .release);
                    continue;
                };
                if (record.oauth.due() > self.store.now()) {
                    watch.status.store(.idle, .release);
                    next = @min(next, record.oauth.due());
                    continue;
                }
                if (record.oauth.refresh == null) {
                    watch.status.store(.needs_auth, .release);
                    continue;
                }
                var work = std.heap.ArenaAllocator.init(gpa);
                defer work.deinit();
                const token = self.store.refresh(work.allocator(), target, transport) catch |err| switch (err) {
                    error.Canceled => return error.Canceled,
                    error.OAuthLoginRequired, error.MissingCredentials, error.EndpointMismatch => {
                        watch.status.store(.needs_auth, .release);
                        continue;
                    },
                    else => {
                        watch.status.store(.retrying, .release);
                        watch.retry_at = self.store.now() +| 15000;
                        next = @min(next, watch.retry_at);
                        continue;
                    },
                };
                watch.status.store(.idle, .release);
                next = @min(next, token.due());
            }
        }
        return next;
    }
};

const fixture: oauth.Target = .{
    .id = "demo",
    .base = "https://example.test/v1",
    .config = .{ .clientId = "native", .issuer = "https://id.test" },
};
const endpoint_url = "https://id.test/token";

const Fake = struct {
    count: std.atomic.Value(u32) = .init(0),
    called: Io.Event = .unset,
    failure: ?anyerror = null,

    fn watch(host: *Refresh, http: *Fake) void {
        host.loop(std.testing.allocator, http);
    }

    pub fn fetch(self: *Fake, a: A, url: Text, body: ?Text) anyerror!V {
        _ = self.count.fetchAdd(1, .monotonic);
        defer self.called.set(std.testing.io);
        try std.testing.expectEqualStrings(endpoint_url, url);
        try std.testing.expectEqualStrings("grant_type=refresh_token&client_id=native&refresh_token=previous", body.?);
        if (self.failure) |err| return err;
        return oauth.document(a,
            \\{"access_token":"rotated","token_type":"bearer","expires_in":3600,"refresh_token":"new"}
        );
    }
};

test "two idle hosts independently wake before expiry and publish one rotation" {
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const store: Store = .{ .dir = tmp.dir, .io = t.io };
    try store.saveKey(a, "other", fixture.base, "untouched");
    var server = fixture;
    server.mcp = true;
    try store.save(a, server, endpoint_url, .{ .access = "separate", .expires = store.now() + 60000 });
    try store.save(a, fixture, endpoint_url, .{ .access = "original", .refresh = "previous", .expires = store.now() + 10000, .refreshAfter = store.now() + 250 });
    var http = Fake{};
    var first = [_]Refresh.Watch{.{ .target = fixture }};
    var second = [_]Refresh.Watch{.{ .target = fixture }};
    var host1: Refresh = .{ .store = store, .watches = &first };
    var host2: Refresh = .{ .store = store, .watches = &second };
    var worker1 = try t.io.concurrent(Fake.watch, .{ &host1, &http });
    defer worker1.cancel(t.io);
    var worker2 = try t.io.concurrent(Fake.watch, .{ &host2, &http });
    defer worker2.cancel(t.io);
    try http.called.waitTimeout(t.io, .{ .duration = .{ .clock = .awake, .raw = .fromSeconds(5) } });
    // A waiter that saw the original token also has to recheck the file.
    const saved = try store.refresh(a, fixture, &http);
    try t.expectEqualStrings("rotated", saved.access);
    try t.expectEqualStrings("new", saved.refresh.?);
    try t.expectEqual(60000, saved.expires - saved.due());
    try t.expectEqualStrings("separate", (try store.resolve(a, server, &http)).access);
    try t.expectEqualStrings("untouched", (try store.apiKey(a, "other", fixture.base)).?);
    try store.logout(a, fixture.id, false);
    try t.expectError(error.MissingCredentials, store.refresh(a, fixture, &http));
    try t.expectEqual(1, http.count.load(.monotonic));
}

test "refresh respects configuration changes, backoff and revoked grants" {
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const store: Store = .{ .dir = tmp.dir, .io = t.io };
    try store.save(a, fixture, endpoint_url, .{ .access = "old", .refresh = "previous", .expires = 0 });
    var http: Fake = .{ .failure = error.OAuthTimeout };
    var changed = fixture;
    changed.config.scope = "other";
    try t.expectError(error.EndpointMismatch, store.resolve(a, changed, &http));
    try t.expectError(error.InvalidCredentials, store.apiKey(a, fixture.id, fixture.base));
    try t.expectEqual(0, http.count.load(.monotonic));
    var watches = [_]Refresh.Watch{.{ .target = fixture }};
    var host: Refresh = .{ .store = store, .watches = &watches };
    _ = try host.scan(t.allocator, &http);
    _ = try host.scan(t.allocator, &http);
    try t.expectEqual(1, http.count.load(.monotonic));
    try t.expectEqual(.retrying, host.status(fixture.id, false));
    http.failure = error.OAuthLoginRequired;
    try t.expectError(error.OAuthLoginRequired, store.resolve(a, fixture, &http));
    try t.expectError(error.OAuthLoginRequired, store.resolve(a, fixture, &http));
    watches[0].retry_at = 0;
    _ = try host.scan(t.allocator, &http);
    try t.expectEqual(.needs_auth, host.status(fixture.id, false));
    try t.expectEqual(2, http.count.load(.monotonic));
}
