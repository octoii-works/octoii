//! Bounded MCP JSON helpers and layered user/project configuration parsing.
const std = @import("std");
const core = @import("octoii_core");
const host_pkg = @import("octoii_host");
const tools = core.tools;
const wire = core.wire;
const settings = host_pkg.settings;
const host = @import("host.zig");
const sse = @import("sse.zig");
const OAuth = host_pkg.oauth;
const json = std.json;
const A = std.mem.Allocator;
const Io = std.Io;
const V = json.Value;
const Text = []const u8;
const eq = std.mem.eql;

pub const max_message = sse.max_message;

pub fn parse(a: A, data: Text) !V {
    try wire.checkJsonBounds(a, data, max_message, 65536);
    const root = try json.parseFromSliceLeaky(V, a, data, .{ .allocate = .alloc_always });
    if (root != .object) return error.InvalidMcpMessage;
    return root;
}

pub fn str(v: V, key: Text) !Text {
    if (v != .object) return error.InvalidMcpMessage;
    const value = v.object.get(key) orelse return error.InvalidMcpMessage;
    return if (value == .string) value.string else error.InvalidMcpMessage;
}

/// Delivered on the operation worker. The callback must copy borrowed text.
pub const Progress = struct {
    context: *anyopaque,
    emit: *const fn (*anyopaque, Io, tools.Progress) void,
};

pub const Project = struct {
    root: Text,
    bytes: Text,
};

pub const Spec = struct {
    roots: bool = false,
    logLevel: ?host.Level = null,
    oauth: ?OAuth.Config = null,
    command: ?Text = null,
    args: []const Text = &.{},
    cwd: ?Text = null,
    env: ?V = null,
    url: ?Text = null,
    headers: ?V = null,
    description: ?Text = null,
    enabled: bool = true,

    fn sameMap(left: ?V, right: ?V) bool {
        const a = left orelse return right == null;
        const b = right orelse return false;
        if (a.object.count() != b.object.count()) return false;
        for (a.object.keys(), a.object.values()) |key, v| {
            const other = b.object.get(key) orelse return false;
            if (!eq(u8, v.string, other.string)) return false;
        }
        return true;
    }

    pub fn same(self: Spec, other: Spec) bool {
        if (self.oauth) |cfg| {
            if (!cfg.same(other.oauth orelse return false)) return false;
        } else if (other.oauth != null) return false;
        if (self.roots != other.roots or self.logLevel != other.logLevel or self.enabled != other.enabled or self.args.len != other.args.len) return false;
        inline for (.{ "command", "cwd", "url", "description" }) |key| {
            const left = @field(self, key);
            const right = @field(other, key);
            if ((left == null) != (right == null) or !eq(u8, left orelse "", right orelse "")) return false;
        }
        for (self.args, other.args) |l, r| if (!eq(u8, l, r)) return false;
        return sameMap(self.env, other.env) and sameMap(self.headers, other.headers);
    }

    pub fn validate(self: Spec) !void {
        if (self.description) |label| if (!tools.validNamespaceDescription(label)) return error.InvalidMcpConfig;
        if ((self.command == null) == (self.url == null)) return error.InvalidMcpConfig;
        if (self.command) |command| {
            if (self.oauth != null or command.len == 0 or self.headers != null or self.args.len > 256) return error.InvalidMcpConfig;
            for (self.args) |arg| if (std.mem.findScalar(u8, arg, 0) != null) return error.InvalidMcpConfig;
            if (std.mem.findScalar(u8, command, 0) != null or std.mem.findScalar(u8, self.cwd orelse "", 0) != null) return error.InvalidMcpConfig;
        } else {
            if (self.args.len != 0 or self.cwd != null or self.env != null) return error.InvalidMcpConfig;
            if (self.oauth) |cfg| try cfg.validate(self.url.?);
            for (self.url.?) |ch| if (ch <= 32 or ch == 127 or ch == '\\') return error.InvalidMcpConfig;
            const uri = try std.Uri.parse(self.url.?);
            if (uri.host == null or uri.user != null or uri.password != null or uri.fragment != null or (!eq(u8, uri.scheme, "https") and !eq(u8, uri.scheme, "http"))) return error.InvalidMcpConfig;
        }
        if (self.env orelse self.headers) |map| {
            if (map != .object or map.object.count() > 64) return error.InvalidMcpConfig;
            for (map.object.keys(), map.object.values()) |key, value| {
                if (value != .string or key.len == 0 or std.mem.findAny(u8, key, "=:\r\n\x00") != null or std.mem.findScalar(u8, value.string, 0) != null) return error.InvalidMcpConfig;
                if (self.headers != null) {
                    if (self.oauth != null and std.ascii.eqlIgnoreCase(key, "Authorization")) return error.InvalidMcpConfig;
                    for (key) |ch| if (!std.ascii.isAlphanumeric(ch) and ch != '-') return error.InvalidMcpConfig;
                    if (std.ascii.startsWithIgnoreCase(key, "Mcp-Param-")) return error.InvalidMcpConfig;
                    for ([_]Text{ "Host", "Content-Length", "Transfer-Encoding", "Connection", "Content-Type", "Accept", "Mcp-Session-Id", "MCP-Protocol-Version", "Mcp-Method", "Mcp-Name", "Last-Event-ID" }) |reserved| if (std.ascii.eqlIgnoreCase(key, reserved)) return error.InvalidMcpConfig;
                    if (std.mem.findAny(u8, value.string, "\r\n") != null or !std.mem.startsWith(u8, self.url.?, "https://")) return error.InvalidMcpConfig;
                }
            }
        }
    }
};

pub const Declaration = struct {
    spec: Spec,
    project: bool,
};

pub const Declarations = std.StringArrayHashMapUnmanaged(Declaration);

fn layer(a: A, declarations: *Declarations, bytes: Text, project_root: ?Text, path: *Text) !void {
    path.* = "mcpServers";
    var root = try parse(a, bytes);
    try settings.stripSchema(&root);
    if (root.object.count() == 0) return;
    if (root.object.count() != 1) return error.InvalidMcpConfig;
    const list = root.object.get("mcpServers") orelse return error.InvalidMcpConfig;
    if (list != .object or list.object.count() > 16) return error.InvalidMcpConfig;
    for (list.object.keys(), list.object.values()) |name, v| {
        if (name.len == 0 or name.len > 128 or std.mem.findScalar(u8, name, '.') != null or eq(u8, name, "mcp") or eq(u8, name, "execute") or std.meta.stringToEnum(tools.Builtin, name) != null) return error.InvalidMcpConfig;
        for (name) |ch| if (ch < 33 or ch == 127) return error.InvalidMcpConfig;
        var spec = settings.typed(Spec, a, v, "mcpServers.*", path) catch |err| switch (err) {
            error.InvalidEnumTag => return error.InvalidMcpConfig,
            else => return err,
        };
        try spec.validate();
        if (project_root) |dir| {
            if (spec.oauth != null) return error.ProjectMcpOAuth;
            if (spec.command != null) {
                const cwd = spec.cwd orelse ".";
                if (!std.fs.path.isAbsolute(cwd)) spec.cwd = try std.fs.path.join(a, &.{ dir, cwd });
            }
        }
        // Replace a whole launch target, including the absence of secrets.
        try declarations.put(a, name, .{ .spec = spec, .project = project_root != null });
        if (declarations.count() > 16) return error.InvalidMcpConfig;
    }
}

pub fn layers(a: A, declarations: *Declarations, user: Text, project: ?Project, path: *Text) !void {
    try layer(a, declarations, user, null, path);
    if (project) |source| {
        if (!std.fs.path.isAbsolute(source.root)) return error.InvalidMcpConfig;
        try layer(a, declarations, source.bytes, source.root, path);
    }
    path.* = "";
}
