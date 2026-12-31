//! A downstream host supplies an in-memory credential source. The parent
//! process checks the HTTP headers and the published files independently.
const std = @import("std");
const oct = @import("octoii_core");
const host_pkg = @import("octoii_host");
const A = std.mem.Allocator;
const Text = []const u8;
const Choice = host_pkg.config.Choice;
const Mode = enum { prepare, drift, restore, stale, denied, anonymous, messages, anthropic_ok, anthropic_denied };

const Host = struct {
    mode: Mode,
    choice: Choice,
    client: *std.http.Client,
    env: ?*const std.process.Environ.Map = null,
    auth_dir: ?std.Io.Dir = null,
    io: std.Io = undefined,
    reads: usize = 0,

    fn isAnthropic(self: *const @This()) bool {
        return self.mode == .anthropic_ok or self.mode == .anthropic_denied;
    }

    pub fn lookup(self: *@This(), _: A, choice: Choice) !?host_pkg.Credentials {
        self.reads += 1;
        if (self.mode == .denied or self.mode == .anonymous) return error.UnexpectedLookup;
        return .{
            .base_url = if (self.mode == .stale) "https://old.invalid" else choice.provider.base_url,
            .api_key = if (self.reads == 1) "probe-vault-first" else "probe-vault-next",
        };
    }

    fn resolve(ctx: *anyopaque, a: A, ref: oct.ModelRef) !oct.Provider {
        const self: *@This() = @ptrCast(@alignCast(ctx));
        if (!std.mem.eql(u8, ref.provider, self.choice.provider.id)) return error.UnexpectedProvider;
        const http = try a.create(host_pkg.HttpProvider);
        if (self.isAnthropic()) {
            const file: host_pkg.config.FileCredentials = .{ .store = .{ .io = self.io, .dir = self.auth_dir.? }, .client = self.client };
            http.* = .{
                .client = self.client,
                .definition = self.choice.provider,
                .streaming = self.choice.streaming,
                .credentials = try self.choice.resolveCredentials(a, null, file, self.env),
            };
            return http.interface();
        }
        const runtime: ?host_pkg.Credentials = if (self.mode == .denied or self.mode == .anonymous)
            .{ .base_url = self.choice.provider.base_url, .api_key = "probe-runtime" }
        else
            null;
        http.* = .{
            .client = self.client,
            .definition = self.choice.provider,
            .streaming = false,
            .credentials = try self.choice.resolveCredentials(a, runtime, self, null),
        };
        return http.interface();
    }

    fn select(_: *anyopaque, _: Text) !void {
        return error.UnexpectedSelection;
    }

    fn observe(_: *anyopaque, event: oct.Event) !void {
        var scratch = std.heap.ArenaAllocator.init(std.heap.page_allocator);
        defer scratch.deinit();
        const bytes = try std.json.Stringify.valueAlloc(scratch.allocator(), event, .{});
        if (std.mem.find(u8, bytes, "probe-") != null) return error.PrivateEvent;
    }
};

pub fn exercise(init: std.process.Init, client: *std.http.Client, root: Text, op: Text) !void {
    const mode = std.meta.stringToEnum(Mode, op) orelse return error.InvalidAction;
    const io = init.io;
    const a = init.arena.allocator();
    const anthropic = mode == .anthropic_ok or mode == .anthropic_denied;
    const url = try std.mem.concat(a, u8, &.{ root, if (mode == .drift) "/changed" else "/v1" });
    const config = if (anthropic)
        \\{"model":"anthropic/claude-sonnet-4-5","providers":{"anthropic":{"models":{"claude-sonnet-4-5":{"contextWindow":200000}}}}}
    else
        try std.json.Stringify.valueAlloc(a, .{
            .model = "fixture/demo",
            .providers = .{ .fixture = .{ .baseUrl = url, .contextWindow = 32768, .stream = false, .protocol = if (mode == .messages) "messages" else "responses", .auth = if (mode == .anonymous) "none" else "apiKey" } },
        }, .{});
    const choice = try (try host_pkg.config.parse(a, config, "{}")).select(null);
    if (anthropic) {
        if (!std.mem.eql(u8, choice.provider.id, "anthropic") or choice.provider.protocol != .messages or
            !std.mem.eql(u8, choice.provider.base_url, "https://api.anthropic.com") or !choice.streaming or
            choice.def.context_window != 200000 or choice.anonymous or choice.oauth != null or
            !std.mem.eql(u8, choice.environmentKey() orelse "", "ANTHROPIC_API_KEY")) return error.InvalidPreset;
    }
    var auth_dir: ?std.Io.Dir = if (anthropic) try std.Io.Dir.cwd().openDir(io, "anthropic-store", .{ .follow_symlinks = false }) else null;
    defer if (auth_dir) |*d| d.close(io);
    var host: Host = .{ .mode = mode, .client = client, .choice = choice, .env = init.environ_map, .auth_dir = auth_dir, .io = io };
    const adapter: host_pkg.HttpProvider = .{ .client = client, .definition = choice.provider, .streaming = if (anthropic) choice.streaming else false };
    const restoring = mode == .drift or mode == .restore;
    const id = oct.ThreadId.init(1, if (restoring) 1 else @as(u74, @backingInt(mode)) + 1);
    const dir = try std.Io.Dir.cwd().openDir(io, "threads", .{});
    defer dir.close(io);
    var disk = if (restoring) try host_pkg.DiskStore.open(io, dir, id) else try host_pkg.DiskStore.create(io, dir, id);
    defer disk.deinit();
    var th = try oct.Thread.init(init.gpa, .{ .id = id, .model = choice.ref, .durable = true, .source = try adapter.source(a, choice.ref), .context_window = choice.def.context_window, .retry_policy = .{ .base_delay_ms = 1 } });
    defer th.deinit();
    var driver: host_pkg.Driver = .{
        .gpa = init.gpa,
        .io = io,
        .store = oct.Store.init(&disk),
        .models = .{ .context = &host, .resolve = Host.resolve, .select = Host.select },
        .observer = .{ .context = &host, .event = Host.observe },
    };
    const initial = if (restoring) try th.restore(2) else try th.step(.{ .prompt = .{
        .timestamp = 1,
        .content = &.{.{ .text = .{ .text = "hello" } }},
    } });
    if (mode == .prepare) {
        // Simulate process exit after publication and before dispatch.
        const receipt = try driver.store.commit(a, initial[0].effect.commit);
        const out = try th.step(.{ .committed = receipt });
        if (out[out.len - 1].effect != .model) return error.MissingModel;
        return;
    }
    driver.drive(&th, initial, null) catch |err| {
        if (mode == .drift and err == error.BindingMismatch and host.reads == 0) return;
        if ((mode == .stale or mode == .denied or mode == .anthropic_denied) and err == error.TurnFailed and th.status() == .idle and
            driver.last_failure != null and driver.last_failure.?.kind == .authentication and
            std.mem.find(u8, driver.last_failure.?.message, "probe-") == null and
            host.reads == @intFromBool(mode == .stale)) return;
        return err;
    };
    if (mode == .anthropic_ok) {
        if (th.status() != .idle) return error.UnexpectedResult;
        const last = th.store.context.getLastOrNull() orelse return error.MissingAnswer;
        if (last != .assistant or !std.mem.eql(u8, last.assistant.content[0].text.text, "anthropic ok")) return error.UnexpectedAnswer;
        return;
    }
    const reads: usize = switch (mode) {
        .restore => 2,
        .anonymous => 0,
        .messages => 1,
        else => return error.UnexpectedSuccess,
    };
    if (host.reads != reads or th.status() != .idle) return error.UnexpectedResult;
}
