//! RFC-0006 configuration. The host supplies bytes and explicit trust decisions.
const std = @import("std");
const Allocator = std.mem.Allocator;
const Value = std.json.Value;
const Tools = @import("thread.zig").ToolSet;
const Tool = @import("root.zig").BuiltinTool;

pub const Layers = struct {
    user: ?[]const u8 = null,
    project: ?[]const u8 = null,
    thread: ?[]const u8 = null,
    runtime: ?[]const u8 = null,
};

pub const Provider = struct {
    protocol: []const u8,
    baseUrl: []const u8,
    contextWindow: ?u32 = null,
    imageInput: bool = true,
    stream: bool = true,
};

pub const Settings = struct {
    model: ?[]const u8 = null,
    reasoning: ?[]const u8 = null,
    shellLogRetentionDays: ?u32 = null,
    providers: Value = .{ .object = .empty },
    tools: struct { disabled: []const Tool = &.{} } = .{},
    compaction: struct { threshold: u8 = 80, keepTurns: u16 = 4, model: ?[]const u8 = null } = .{},
    mcp: Value = .{ .object = .empty },

    pub fn provider(self: Settings, arena: Allocator, name: []const u8) !Provider {
        const item = self.providers.object.get(name) orelse return error.UnknownProvider;
        return std.json.parseFromValueLeaky(Provider, arena, item, .{});
    }
};

pub fn splitModel(value: []const u8) !struct { provider: []const u8, model: []const u8 } {
    const split = std.mem.findScalar(u8, value, '/') orelse return error.InvalidModel;
    if (split == 0 or split + 1 == value.len or value.len > 512) return error.InvalidModel;
    for (value) |c| if (c <= 32 or c == 127) return error.InvalidModel;
    return .{ .provider = value[0..split], .model = value[split + 1 ..] };
}

fn restrict(tools: *Tools, disabled: []const Tool) void {
    for (disabled) |tool| switch (tool) {
        inline else => |tag| @field(tools, @tagName(tag)) = false,
    };
}

fn merge(arena: Allocator, dst: *Value, src: Value) !void {
    if (src != .object or dst.* != .object) {
        dst.* = src;
        return;
    }
    var it = src.object.iterator();
    while (it.next()) |entry| {
        const field = try dst.object.getOrPut(arena, entry.key_ptr.*);
        if (field.found_existing) try merge(arena, field.value_ptr, entry.value_ptr.*) else field.value_ptr.* = entry.value_ptr.*;
    }
}

pub const max_bytes = 256 * 1024;
fn parse(arena: Allocator, bytes: []const u8) !Value {
    if (bytes.len > max_bytes) return error.ConfigTooLarge;
    var scanner = std.json.Scanner.initCompleteInput(arena, bytes);
    defer scanner.deinit();
    while (try scanner.next() != .end_of_document) {
        if (scanner.stackHeight() > 24) return error.ConfigTooDeep;
    }
    const value = try std.json.parseFromSliceLeaky(Value, arena, bytes, .{ .allocate = .alloc_always });
    if (value != .object) return error.ExpectedObject;
    return value;
}

/// Locations refer only to schema literals. Never retain input bytes or
/// interpolate arbitrary keys from an untrusted project into diagnostics.
pub const Diagnostic = struct {
    layer: []const u8 = "",
    field: []const u8 = "$",
};

fn checkFields(comptime T: type, comptime prefix: []const u8, value: Value, diag: *Diagnostic) !void {
    if (value != .object) return error.ExpectedObject;
    fields: for (value.object.keys(), value.object.values()) |key, field| {
        inline for (@typeInfo(T).@"struct".field_names, @typeInfo(T).@"struct".field_types) |name, Field| {
            if (std.mem.eql(u8, key, name)) {
                diag.field = prefix ++ name;
                if (Field == Value) {
                    if (field != .object) return error.ExpectedObject;
                } else if (Field == []const Tool) {
                    if (field != .array) return error.ExpectedArray;
                    for (field.array.items) |item| {
                        if (item != .string or Tool.fromName(item.string) == null) return error.InvalidTool;
                    }
                } else if (Field == ?[]const u8 or Field == []const u8) {
                    if (Field == ?[]const u8 and field == .null) continue :fields;
                    if (field != .string) return error.ExpectedString;
                } else if (Field == bool) {
                    if (field != .bool) return error.ExpectedBoolean;
                } else if (@typeInfo(Field) == .@"struct") {
                    try checkFields(Field, prefix ++ name ++ ".", field, diag);
                } else {
                    if (Field == ?u32 and field == .null) continue :fields;
                    const Int = if (Field == ?u32) u32 else Field;
                    if (field != .integer or std.math.cast(Int, field.integer) == null) return error.InvalidInteger;
                }
                continue :fields;
            }
        }
        diag.field = prefix ++ "<unknown>";
        return error.UnknownField;
    }
}

fn validate(arena: Allocator, value: Value, diag: *Diagnostic) !Settings {
    try checkFields(Settings, "", value, diag);
    diag.field = "$";
    const settings = try std.json.parseFromValueLeaky(Settings, arena, value, .{});
    diag.field = "shellLogRetentionDays";
    if (settings.shellLogRetentionDays) |days| if (days == 0 or days > 36500) return error.InvalidRetention;
    diag.field = "compaction.threshold";
    if (settings.compaction.threshold == 0 or settings.compaction.threshold > 100) return error.InvalidThreshold;
    diag.field = "model";
    if (settings.model) |model| _ = try splitModel(model);
    diag.field = "compaction.model";
    if (settings.compaction.model) |model| _ = try splitModel(model);
    if (settings.providers != .object or settings.mcp != .object) return error.ExpectedObject;
    for (settings.providers.object.keys()) |key| {
        diag.field = "providers";
        if (key.len == 0 or std.mem.findScalar(u8, key, '/') != null) return error.InvalidProvider;
        const fields = settings.providers.object.get(key).?;
        try checkFields(Provider, "providers.*.", fields, diag);
        inline for (.{ "protocol", "baseUrl" }) |name| {
            diag.field = "providers.*." ++ name;
            if (!fields.object.contains(name)) return error.MissingField;
        }
        const binding = try settings.provider(arena, key);
        diag.field = "providers.*.contextWindow";
        if (binding.contextWindow == 0) return error.InvalidModelLimit;
        diag.field = "providers.*.protocol";
        if (binding.protocol.len == 0) return error.InvalidProvider;
        diag.field = "providers.*.baseUrl";
        const uri = std.Uri.parse(binding.baseUrl) catch return error.InvalidEndpoint;
        if (uri.host == null or uri.user != null or uri.password != null or uri.query != null or uri.fragment != null or
            (!std.mem.eql(u8, uri.scheme, "https") and !std.mem.eql(u8, uri.scheme, "http"))) return error.InvalidEndpoint;
    }
    return settings;
}

pub const Config = struct {
    arena: ?std.heap.ArenaAllocator = null,
    revision: u64 = 0,
    settings: Settings = .{},
    tools: Tools = .{},
    project_candidates: Value = .{ .object = .empty },

    pub fn deinit(self: *Config) void {
        if (self.arena) |arena| arena.deinit();
        self.* = .{};
    }

    /// Candidate endpoints and services require an independent host binding.
    /// A successful reload invalidates all borrowed views of the old revision.
    pub fn reload(self: *Config, gpa: Allocator, layers: Layers, capabilities: Tools) !void {
        var diag: Diagnostic = .{};
        return self.reloadChecked(gpa, layers, capabilities, &diag);
    }

    pub fn reloadChecked(self: *Config, gpa: Allocator, layers: Layers, capabilities: Tools, diag: *Diagnostic) !void {
        var state = std.heap.ArenaAllocator.init(gpa);
        errdefer state.deinit();
        const arena = state.allocator();
        var root: Value = .{ .object = .empty };
        var candidates: Value = .{ .object = .empty };
        var allowed = capabilities;
        var settings: Settings = .{};
        inline for (@typeInfo(Layers).@"struct".field_names) |name| {
            if (@field(layers, name)) |bytes| {
                diag.* = .{ .layer = name };
                var layer = try parse(arena, bytes);
                if (comptime std.mem.eql(u8, name, "project")) {
                    if (layer.object.contains("shellLogRetentionDays")) {
                        diag.field = "shellLogRetentionDays";
                        return error.UntrustedRetention;
                    }
                    for ([_][]const u8{ "providers", "mcp" }) |field| {
                        if (layer.object.fetchSwapRemove(field)) |item|
                            try candidates.object.put(arena, field, item.value);
                    }
                    _ = try validate(arena, candidates, diag);
                }
                try merge(arena, &root, layer);
                settings = try validate(arena, root, diag);
                if (comptime std.mem.eql(u8, name, "user")) restrict(&allowed, settings.tools.disabled);
            }
        }
        restrict(&allowed, settings.tools.disabled);
        diag.* = .{};
        const revision = try std.math.add(u64, self.revision, 1);
        self.deinit();
        self.* = .{ .arena = state, .revision = revision, .settings = settings, .tools = allowed, .project_candidates = candidates };
    }
};

const testing = std.testing;
test "project candidates cannot redirect user credentials or restore disabled tools" {
    var config: Config = .{};
    defer config.deinit();
    try config.reload(testing.allocator, .{
        .user =
        \\{"model":"p/a","providers":{"p":{"protocol":"responses","baseUrl":"https://example.org/v1"}},"tools":{"disabled":["shell"]},"compaction":{"threshold":72}}
        ,
        .project =
        \\{"providers":{"p":{"protocol":"completions","baseUrl":"http://localhost:1234"}},"tools":{"disabled":[]},"compaction":{"keepTurns":2}}
        ,
        .thread =
        \\{"model":"p/b"}
        ,
        .runtime =
        \\{"model":"p/org/c"}
        ,
    }, .{ .shell = true });
    try testing.expect(!config.tools.shell);
    try testing.expectEqualStrings("org/c", (try splitModel(config.settings.model.?)).model);
    try testing.expectEqual(72, config.settings.compaction.threshold);
    try testing.expectEqual(2, config.settings.compaction.keepTurns);
    try testing.expectEqualStrings("https://example.org/v1", (try config.settings.provider(config.arena.?.allocator(), "p")).baseUrl);
    try testing.expect(config.project_candidates.object.contains("providers"));
}

test "invalid reload preserves the previous revision" {
    var config: Config = .{};
    defer config.deinit();
    try config.reload(testing.allocator, .{ .user = "{\"model\":\"local/example\"}" }, .{});
    for ([_][]const u8{ "{\"tools\":{\"disabled\":[\"invalid\"]}}", "{\"model\":\"bad\"}", "{\"a\":1}", "{\"model\":\"p/a\",\"model\":\"p/b\"}", "{\"compaction\":{\"threshold\":101}}" }) |invalid| {
        if (config.reload(testing.allocator, .{ .project = invalid }, .{})) |_| return error.ExpectedFailure else |_| {}
        try testing.expectEqual(1, config.revision);
        try testing.expectEqualStrings("local/example", config.settings.model.?);
    }
}

test "fuzz bounded configuration loading" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var config: Config = .{};
            defer config.deinit();
            var buf: [2048]u8 = undefined;
            config.reload(testing.allocator, .{ .user = buf[0..smith.slice(&buf)] }, .{}) catch {};
        }
    }.check, .{});
}

test "configuration errors identify the layer and schema field without retaining candidate data" {
    var current: Config = .{};
    defer current.deinit();
    var diag: Diagnostic = .{};
    try current.reloadChecked(testing.allocator, .{ .user =
        \\{"model":"p/model","providers":{"p":{"protocol":"responses","baseUrl":"https://example.org","contextWindow":8192}}}
    }, .{}, &diag);
    const Case = struct { json: []const u8, field: []const u8 };
    for ([_]Case{
        .{ .json =
        \\{"tools":{"disabled":["unknown"]}}
        , .field = "tools.disabled" },
        .{ .json =
        \\{"providers":{"hidden":{"protocol":"responses","baseUrl":"https://example.org","contextWindow":"4096"}}}
        , .field = "providers.*.contextWindow" },
        .{ .json =
        \\{"providers":{"hidden":{"baseUrl":"https://example.org"}}}
        , .field = "providers.*.protocol" },
        .{ .json =
        \\{"compaction":{"keepTurns":-1}}
        , .field = "compaction.keepTurns" },
        .{ .json =
        \\{"tools":{"private-key":true}}
        , .field = "tools.<unknown>" },
    }) |case| {
        if (current.reloadChecked(testing.allocator, .{ .project = case.json }, .{}, &diag)) |_| return error.ExpectedFailure else |_| {}
        try testing.expectEqualStrings("project", diag.layer);
        try testing.expectEqualStrings(case.field, diag.field);
        try testing.expectEqual(1, current.revision);
        try testing.expectEqualStrings("p/model", current.settings.model.?);
    }
    try current.reloadChecked(testing.allocator, .{ .runtime =
        \\{"compaction":{"threshold":70}}
    }, .{}, &diag);
    try testing.expectEqualStrings("", diag.layer);
    try testing.expectEqual(2, current.revision);
}

test "only an explicit trusted lifetime can expire native shell logs" {
    var config: Config = .{};
    defer config.deinit();
    try config.reload(testing.allocator, .{}, .{});
    try testing.expectEqual(null, config.settings.shellLogRetentionDays);
    const setting = "{\"shellLogRetentionDays\":7}";
    try testing.expectError(error.UntrustedRetention, config.reload(testing.allocator, .{ .project = setting }, .{}));
    try testing.expectError(error.InvalidRetention, config.reload(testing.allocator, .{ .user = "{\"shellLogRetentionDays\":0}" }, .{}));
    try config.reload(testing.allocator, .{ .user = setting }, .{});
    try testing.expectEqual(7, config.settings.shellLogRetentionDays.?);
}
