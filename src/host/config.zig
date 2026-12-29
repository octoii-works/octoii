//! Bounded, offline CLI configuration. Secrets never enter model definitions.
const std = @import("std");
const model = @import("../model.zig");
const wire = @import("../message/wire.zig");
const http = @import("../native/http.zig");
const OAuth = @import("../native/oauth.zig");
const Store = @import("../native/auth.zig").Store;
const A = std.mem.Allocator;
const Text = []const u8;
const Value = std.json.Value;
const eql = std.mem.eql;
const Limit = 1024 * 1024;

const File = struct {
    model: ?Text = null,
    providers: ?Value = null,
    reasoning: ?model.Reasoning = null,
    tools: struct { disabled: []const Text = &.{} } = .{},
    compaction: struct { model: ?Text = null, reserveTokens: u32 = 16384, keepRecentTokens: u32 = 20000 } = .{},
    shellLogRetentionDays: ?u32 = null,
    oauthBackgroundRefresh: bool = false,
};
const Provider = struct {
    baseUrl: ?Text = null,
    protocol: ?model.Protocol = null,
    auth: ?enum { none, apiKey, oauth } = null,
    oauth: ?OAuth.Config = null,
    stream: bool = true,
    models: ?Value = null,
    contextWindow: ?u32 = null,
    imageInput: bool = false,
};
const Definition = struct {
    contextWindow: u32,
    maxOutputTokens: ?u32 = null,
    name: ?Text = null,
    protocol: ?model.Protocol = null,
    reasoning: bool = false,
    tools: bool = true,
    input: []const enum { text, image } = &.{.text},
    pricing: ?struct { input: ?f64 = null, output: ?f64 = null, cacheRead: ?f64 = null, cacheWrite: ?f64 = null } = null,

    fn resolve(self: Definition, id: Text) !model.ModelDefinition {
        if (id.len == 0 or id.len > 4096 or self.contextWindow == 0 or self.maxOutputTokens == 0) return error.InvalidModel;
        var text = false;
        var image = false;
        for (self.input) |kind| switch (kind) {
            .text => text = true,
            .image => image = true,
        };
        if (!text) return error.InvalidModel;
        var def: model.ModelDefinition = .{ .id = id, .name = self.name, .protocol = self.protocol, .context_window = self.contextWindow, .max_output_tokens = self.maxOutputTokens, .tools = self.tools, .reasoning = self.reasoning, .image_input = image };
        if (self.pricing) |p| {
            for ([_]?f64{ p.input, p.output, p.cacheRead, p.cacheWrite }) |rate| if (rate) |value| if (value < 0 or !std.math.isFinite(value)) return error.InvalidPricing;
            def.pricing = .{ .input = p.input, .output = p.output, .cache_read = p.cacheRead, .cache_write = p.cacheWrite };
        }
        return def;
    }
};

pub const Choice = struct {
    ref: model.ModelRef,
    provider: model.ProviderDefinition,
    def: model.ModelDefinition,
    streaming: bool,
    env_key: ?Text,
    anonymous: bool,
    oauth: ?OAuth.Config = null,

    pub fn target(self: Choice) OAuth.Target {
        return .{ .id = self.provider.id, .base = self.provider.base_url, .config = self.oauth.? };
    }
};

pub const Config = struct {
    choices: []const Choice,
    output_retention_days: ?u32 = null,
    oauth_background_refresh: bool = false,
    selected: ?Text,
    compaction_model: ?model.ModelRef = null,
    reasoning: ?model.Reasoning,
    disabled: []const Text,
    reserve: u32,
    keep: u32,

    pub fn select(self: Config, override: ?Text) !Choice {
        const ref = try model.ModelRef.parse(override orelse self.selected orelse return error.ModelRequired);
        return self.find(ref);
    }

    pub fn find(self: Config, ref: model.ModelRef) !Choice {
        const item = try self.lookup(ref);
        if (self.reasoning != null and !item.def.reasoning) return error.UnsupportedReasoning;
        return item;
    }

    // A summary or frozen attempt has its own generation options.
    pub fn lookup(self: Config, ref: model.ModelRef) !Choice {
        for (self.choices) |item| if (eql(u8, ref.provider, item.ref.provider) and eql(u8, ref.id, item.ref.id)) return item;
        return error.UnknownModel;
    }

    pub fn summary(self: Config) !?Choice {
        const ref = self.compaction_model orelse return null;
        return self.lookup(ref) catch return error.UnknownCompactionModel;
    }

    pub fn enabled(self: Config, name: Text) bool {
        for (self.disabled) |item| if (eql(u8, item, name)) return false;
        return true;
    }
};

const settings = @import("settings.zig");

fn object(a: A, bytes: Text) !Value {
    try wire.checkJsonBounds(a, bytes, Limit, 65536);
    var v = try std.json.parseFromSliceLeaky(Value, a, bytes, .{ .allocate = .alloc_always });
    if (v != .object) return error.ExpectedObject;
    try settings.stripSchema(&v);
    return v;
}

fn merge(a: A, base: *Value, layer: Value) !void {
    if (base.* != .object or layer != .object) {
        base.* = layer;
        return;
    }
    for (layer.object.keys(), layer.object.values()) |k, v| {
        if (base.object.getPtr(k)) |entry| try merge(a, entry, v) else try base.object.put(a, k, v);
    }
}

pub fn parse(a: A, user: Text, project: Text) !Config {
    var path: Text = "";
    return parseChecked(a, user, project, &path);
}

pub fn parseChecked(a: A, user: Text, project: Text, path: *Text) !Config {
    path.* = "";
    var v = try object(a, user);
    const original = try settings.typed(File, a, v, "", path);
    const local = try object(a, project);
    inline for (.{ "shellLogRetentionDays", "oauthBackgroundRefresh" }) |key| {
        if (local.object.contains(key)) {
            path.* = key;
            return error.UserOnlySetting;
        }
    }
    if (local.object.get("providers")) |providers| {
        path.* = "providers";
        if (providers != .object) return error.ExpectedObject;
        for (providers.object.values()) |entry| {
            if (entry != .object or entry.object.count() != 1 or !entry.object.contains("models") or entry.object.get("models").? != .object) return error.UntrustedProvider;
        }
    }
    try merge(a, &v, local);
    const file = try settings.typed(File, a, v, "", path);
    path.* = "model";
    if (file.model) |ref| {
        const selected = try model.ModelRef.parse(ref);
        if (selected.provider.len > 1024 or selected.id.len > 4096) return error.InvalidModelRef;
    }
    path.* = "compaction.model";
    const compaction_model = if (file.compaction.model) |name| try model.ModelRef.parse(name) else null;
    if (compaction_model) |ref| if (ref.provider.len > 1024 or ref.id.len > 4096) return error.InvalidModelRef;
    path.* = "compaction.reserveTokens";
    if (file.compaction.reserveTokens == 0) return error.InvalidLimits;
    path.* = "shellLogRetentionDays";
    if (file.shellLogRetentionDays == 0 or (file.shellLogRetentionDays orelse 1) > 36500) return error.InvalidLimits;
    path.* = "tools.disabled";
    const disabled = try std.mem.concat(a, Text, &.{ original.tools.disabled, file.tools.disabled });
    for (disabled) |name| if (!eql(u8, name, "execute") and std.meta.stringToEnum(@import("../tools.zig").Builtin, name) == null and std.mem.findScalar(u8, name, '.') == null) return error.UnknownTool;
    var choices: std.ArrayList(Choice) = .empty;
    path.* = "model";
    const primary = if (original.model) |name| try model.ModelRef.parse(name) else null;
    path.* = "providers";
    if (file.providers) |providers| {
        if (providers != .object) return error.ExpectedObject;
        for (providers.object.keys(), providers.object.values()) |id, p| {
            path.* = "providers.*";
            if (id.len == 0 or id.len > 1024 or std.mem.findScalar(u8, id, '/') != null) return error.InvalidProvider;
            const spec = try settings.typed(Provider, a, p, "providers.*", path);
            var preset: ?model.Preset = null;
            for (model.presets) |known| if (eql(u8, id, known.id)) {
                preset = known;
            };
            path.* = "providers.*.baseUrl";
            const base = spec.baseUrl orelse if (preset) |k| k.base_url else return error.MissingEndpoint;
            path.* = "providers.*.oauth";
            if (spec.oauth) |cfg| {
                if ((spec.auth != null and spec.auth != .oauth) or eql(u8, id, "anthropic")) return error.InvalidOAuthConfig;
                try cfg.validate(base);
            } else if (spec.auth == .oauth) return error.InvalidOAuthConfig;
            path.* = "providers.*.protocol";
            const protocol = spec.protocol orelse if (preset) |k| k.protocol else return error.MissingProtocol;
            path.* = "providers.*.baseUrl";
            for (base) |ch| if (ch <= 32 or ch == 127 or ch == '\\') return error.InvalidEndpoint;
            const uri = try std.Uri.parse(base);
            if (uri.host == null or uri.user != null or uri.password != null or uri.query != null or uri.fragment != null or (!eql(u8, uri.scheme, "https") and !eql(u8, uri.scheme, "http"))) return error.InvalidEndpoint;
            var defs: std.ArrayList(model.ModelDefinition) = .empty;
            path.* = "providers.*.models";
            if (spec.models) |models| {
                if (models != .object) return error.ExpectedObject;
                for (models.object.keys(), models.object.values()) |key, item| {
                    const def = try settings.typed(Definition, a, item, "providers.*.models.*", path);
                    path.* = if (def.contextWindow == 0) "providers.*.models.*.contextWindow" else if (def.maxOutputTokens == 0) "providers.*.models.*.maxOutputTokens" else "providers.*.models.*";
                    try defs.append(a, try def.resolve(key));
                }
            }
            // A provider-level capacity describes only the explicit user model.
            path.* = "providers.*.contextWindow";
            if (spec.contextWindow) |w| {
                if (w == 0 or primary == null or !eql(u8, primary.?.provider, id)) return error.InvalidLimits;
                for (defs.items) |def| {
                    if (eql(u8, def.id, primary.?.id)) break;
                } else try defs.append(a, .{ .id = primary.?.id, .context_window = w, .image_input = spec.imageInput });
            }
            const provider: model.ProviderDefinition = .{ .id = id, .base_url = base, .protocol = protocol, .models = defs.items };
            for (defs.items) |def| try choices.append(a, .{ .ref = .{ .provider = id, .id = def.id }, .def = def, .provider = provider, .streaming = spec.stream, .oauth = spec.oauth, .anonymous = spec.auth == .none or (spec.auth == null and preset == null and eql(u8, uri.scheme, "http")), .env_key = if (spec.oauth == null and preset != null and eql(u8, base, preset.?.base_url)) preset.?.api_key_env else null });
        }
    }
    path.* = "";
    return .{ .output_retention_days = original.shellLogRetentionDays, .compaction_model = compaction_model, .oauth_background_refresh = original.oauthBackgroundRefresh, .choices = choices.items, .selected = file.model, .reasoning = file.reasoning, .disabled = disabled, .reserve = file.compaction.reserveTokens, .keep = file.compaction.keepRecentTokens };
}

pub fn readOptional(a: A, io: std.Io, dir: std.Io.Dir, path: Text) !Text {
    const f = dir.openFile(io, path, .{ .follow_symlinks = false }) catch |err| switch (err) {
        error.FileNotFound => return "{}",
        else => return err,
    };
    defer f.close(io);
    const stat = try f.stat(io);
    if (stat.kind != .file or stat.size > Limit) return error.InvalidFile;
    if (eql(u8, path, "auth.json") and stat.permissions.toMode() & 0o077 != 0) return error.InsecureAuthFile;
    const buf = try a.alloc(u8, @intCast(stat.size));
    if (try f.readPositionalAll(io, buf, 0) != buf.len) return error.ReadFailed;
    return buf;
}

pub fn credentials(a: A, io: std.Io, dir: std.Io.Dir, env: *const std.process.Environ.Map, choice: Choice, client: *std.http.Client) !?http.Credentials {
    if (choice.anonymous) return null;
    const store: Store = .{ .dir = dir, .io = io };
    const base = choice.provider.base_url;
    const token = if (choice.oauth != null)
        try store.access(a, choice.target(), client)
    else
        try store.apiKey(a, choice.provider.id, base) orelse env.get(choice.env_key orelse return error.MissingCredentials) orelse return error.MissingCredentials;
    const value: http.Credentials = .{ .base_url = base, .api_key = token, .bearer = choice.oauth != null };
    try value.validate(base);
    return value;
}

test "configuration scopes provider defaults, preserves user exclusions and rejects endpoint overrides" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const bytes =
        \\{"model":"openrouter/team/demo","tools":{"disabled":["shell"]},"providers":{"openrouter":{"contextWindow":8192,"models":{"other":{"contextWindow":4096,"input":["image","text"]}}}}}
    ;
    const config = try parse(a, bytes, "{\"tools\":{\"disabled\":[]}}");
    try std.testing.expect(!config.enabled("shell"));
    try std.testing.expectEqual(8192, (try config.select(null)).def.context_window);
    try std.testing.expect((try config.select("openrouter/other")).def.image_input);
    try std.testing.expectError(error.UnknownModel, config.select("openrouter/missing"));
    try std.testing.expectError(error.UntrustedProvider, parse(a, bytes, "{\"providers\":{\"openrouter\":{\"baseUrl\":\"https://other.invalid\"}}}"));
    try std.testing.expectError(error.UnknownField, parse(a, "{\"apiKey\":\"never\"}", "{}"));
    try std.testing.expectError(error.DuplicateField, parse(a, "{\"model\":1,\"model\":2}", "{}"));
}

test "fuzz bounded configuration" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var buf: [4096]u8 = undefined;
            _ = parse(arena.allocator(), buf[0..smith.slice(&buf)], "{}") catch {};
        }
    }.check, .{});
}

pub fn updateCredentials(a: A, io: std.Io, dir: std.Io.Dir, choice: Choice, key: ?Text) !void {
    const store: Store = .{ .dir = dir, .io = io };
    if (key) |secret| {
        if (choice.anonymous or choice.oauth != null) return error.AuthenticationDisabled;
        try store.saveKey(a, choice.provider.id, choice.provider.base_url, secret);
    } else try store.logout(a, choice.provider.id, false);
}

test "only trusted provider configuration can opt into public client login" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const bytes =
        \\{"model":"openrouter/demo","providers":{"openrouter":{"contextWindow":8192,"auth":"oauth","oauth":{"issuer":"https://id.test","clientId":"app"}}}}
    ;
    const choice = try (try parse(a, bytes, "{}")).select(null);
    try std.testing.expect(choice.env_key == null and choice.oauth != null and !choice.anonymous);
    try std.testing.expectError(error.UntrustedProvider, parse(a, "{}", bytes));
    try std.testing.expectError(error.InvalidOAuthConfig, parse(a,
        \\{"providers":{"anthropic":{"oauth":{"issuer":"https://id.test","clientId":"app"}}}}
    , "{}"));
    try std.testing.expectError(error.InvalidOAuthConfig, parse(a,
        \\{"providers":{"openrouter":{"auth":"oauth"}}}
    , "{}"));
}

test "background OAuth refresh is opt-in at user scope only" {
    var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const enabled =
        \\{"oauthBackgroundRefresh":true}
    ;
    const disabled =
        \\{"oauthBackgroundRefresh":false}
    ;
    try std.testing.expect(!(try parse(a, "{}", "{}")).oauth_background_refresh);
    try std.testing.expect(!(try parse(a, disabled, "{}")).oauth_background_refresh);
    try std.testing.expect((try parse(a, enabled, "{}")).oauth_background_refresh);
    try std.testing.expectError(error.UserOnlySetting, parse(a, "{}", enabled));
    try std.testing.expectError(error.UserOnlySetting, parse(a, enabled, disabled));
}
