//! Native transport boundary. Prepared requests never own host bindings.
const std = @import("std");
const core = @import("octoii");
const http = @import("http.zig");
const Allocator = std.mem.Allocator;

pub const Registration = struct {
    binding: core.provider.Binding,
    context_window: u32,
    image_input: bool = true,
};

pub const Prepared = union(enum) {
    network: struct { config: core.config.Provider, token: ?[]const u8, body: []const u8 },
    registered: struct { binding: core.provider.Binding, request: core.provider.Request, digest: [32]u8 },

    pub fn fingerprintInput(self: *const Prepared) []const u8 {
        return switch (self.*) {
            .network => |n| n.body,
            .registered => |*r| &r.digest,
        };
    }

    pub fn send(self: Prepared, client: *std.http.Client, arena: Allocator, observer: ?core.stream.Observer, report: *http.Report) !core.model.Response {
        switch (self) {
            .network => |n| return http.generate(client, arena, n.config, n.token, n.body, observer, report),
            .registered => |r| {
                const b = r.binding;
                return core.provider.externalWithUsage(client.allocator, arena, &.{b}, b.name, b.version, r.request, &report.usage);
            },
        }
    }
};

pub const Endpoint = struct {
    model: []const u8,
    id: u64,
    window: u32,
    images: bool,
    source: union(enum) {
        network: struct { config: core.config.Provider, protocol: core.provider.Protocol, token: ?[]const u8 },
        registered: core.provider.Binding,
    },

    pub fn init(arena: Allocator, settings: core.config.Settings, name: []const u8, credentials: ?[]const u8, registrations: []const Registration) !Endpoint {
        const target = try core.config.splitModel(name);
        if (registrations.len > 128) return error.TooManyBindings;
        var selected: ?Registration = null;
        for (registrations, 0..) |entry, i| {
            const b = entry.binding;
            try b.validate();
            if (entry.context_window == 0 or std.mem.findScalar(u8, b.name, '/') != null) return error.InvalidBinding;
            if (settings.providers.object.contains(b.name)) return error.DuplicateBinding;
            for (registrations[0..i]) |prev| if (std.mem.eql(u8, prev.binding.name, b.name)) return error.DuplicateBinding;
            if (std.mem.eql(u8, target.provider, b.name)) selected = entry;
        }
        if (selected) |r| {
            const identity = try std.json.Stringify.valueAlloc(arena, .{ .target = name, .version = r.binding.version, .window = r.context_window, .images = r.image_input }, .{});
            return .{ .model = target.model, .id = std.hash.Wyhash.hash(0, identity), .window = r.context_window, .images = r.image_input, .source = .{ .registered = r.binding } };
        }
        const config = try settings.provider(arena, target.provider);
        const protocol = std.meta.stringToEnum(core.provider.Protocol, config.protocol) orelse return error.UnsupportedProtocol;
        const token = if (credentials) |data| try http.auth(arena, data, target.provider, config.baseUrl) else null;
        const identity = try std.json.Stringify.valueAlloc(arena, .{ .target = name, .provider = config }, .{});
        return .{ .model = target.model, .id = std.hash.Wyhash.hash(0, identity), .window = config.contextWindow orelse return error.MissingLimit, .images = config.imageInput, .source = .{ .network = .{ .config = config, .protocol = protocol, .token = token } } };
    }

    pub fn encode(self: Endpoint, arena: Allocator, request: core.provider.Request) !Prepared {
        var projected = request;
        switch (self.source) {
            .network => |n| {
                projected.stream = n.config.stream;
                return .{ .network = .{ .config = n.config, .token = n.token, .body = try core.provider.encode(arena, n.protocol, projected) } };
            },
            .registered => |b| {
                projected.stream = b.events != null;
                var buf: [2048]u8 = undefined;
                var hash = std.Io.Writer.Hashing(std.crypto.hash.Blake3).init(&buf);
                try std.json.Stringify.value(projected, .{ .emit_strings_as_arrays = true }, &hash.writer);
                try hash.writer.flush();
                var digest: [32]u8 = undefined;
                hash.hasher.final(&digest);
                return .{ .registered = .{ .request = projected, .binding = b, .digest = digest } };
            },
        }
    }

    pub fn makeTarget(self: Endpoint, fixed: u64, threshold: u8, images: bool) core.compaction.Target {
        return .{
            .id = self.id,
            .fixed = fixed,
            .images = images and self.images,
            .count = @import("conversation.zig").count,
            .limits = core.context.Limits.forWindow(self.window, threshold),
        };
    }
};
