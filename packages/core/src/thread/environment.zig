//! Build immutable thread capabilities and track declared system toolsets.
const std = @import("std");
const Env = @import("../env.zig").ExecutionEnv;
const tools = @import("../tools.zig");
const msg = @import("../message.zig");
const projection = @import("../context.zig");
const A = std.mem.Allocator;
const Text = []const u8;

pub fn copyOffline(a: A, namespaces: []const Text, defs: []const tools.ToolDefinition) ![]const Text {
    if (namespaces.len > 1024) return error.InvalidTools;
    const owned = try a.alloc(Text, namespaces.len);
    var seen: std.StringHashMapUnmanaged(void) = .empty;
    for (namespaces, owned) |name, *copy| {
        if (name.len == 0 or name.len > 254 or !std.unicode.utf8ValidateSlice(name) or
            std.mem.findScalar(u8, name, '.') != null or std.meta.stringToEnum(tools.Builtin, name) != null or
            std.mem.eql(u8, name, "execute") or (try seen.getOrPut(a, name)).found_existing) return error.InvalidTools;
        copy.* = try a.dupe(u8, name);
    }
    for (defs) |def| {
        const dot = std.mem.findScalar(u8, def.name, '.') orelse return error.InvalidToolName;
        if (seen.contains(def.name[0..dot])) return error.InvalidTools;
    }
    return owned;
}

pub fn externalFor(th: anytype, a: A, defs: []const tools.ToolDefinition) ![]const tools.ToolDefinition {
    if (defs.len > 1024) return error.DirectoryLimit;
    if (th.settings.disabled_tools.len == 0) return defs;
    var kept: std.ArrayList(tools.ToolDefinition) = .empty;
    for (defs) |def| if (!disabled(th, def.name)) try kept.append(a, def);
    return kept.items;
}

pub fn catalogFor(th: anytype, a: A, env: ?Env, code: bool, external: []const tools.ToolDefinition) !tools.Catalog {
    var catalog: tools.Catalog = if (env) |e| try tools.Catalog.init(a, e, th.settings.hooks) else .{};
    if (th.settings.disabled_tools.len != 0) {
        var filtered: std.ArrayList(tools.ToolDefinition) = .empty;
        for (catalog.definitions) |def| if (!disabled(th, def.name)) try filtered.append(a, def);
        catalog.definitions = filtered.items;
        if (catalog.binding) |binding| {
            var hash = std.crypto.hash.Blake3.init(.{});
            hash.update(binding);
            for (filtered.items) |def| hash.update(def.name);
            var digest: [32]u8 = undefined;
            hash.final(&digest);
            catalog.binding = try a.dupe(u8, &std.fmt.bytesToHex(digest, .lower));
        }
    }
    if (code and !disabled(th, "execute")) try @import("../codemode/catalog.zig").enable(&catalog, a, try externalFor(th, a, external));
    return catalog;
}

fn disabled(th: anytype, name: Text) bool {
    for (th.settings.disabled_tools) |s| if (std.mem.eql(u8, s, name)) return true;
    return false;
}

/// Thread preferences may only subtract from the current host capabilities.
/// Keep the original execution binding for recovery and in-flight tool results.
pub fn filter(a: A, base: tools.Catalog, config: @import("../storage.zig").ThreadConfig) !?tools.Catalog {
    if (config.disabled_tools == null) return null;
    var direct: std.ArrayList(tools.ToolDefinition) = .empty;
    for (base.definitions) |def| {
        if (!config.disabled(def.name) and !std.mem.eql(u8, def.name, "execute")) try direct.append(a, def);
    }
    var result: tools.Catalog = .{ .definitions = direct.items };
    if (base.code_prompt != null and !config.disabled("execute")) {
        var external: std.ArrayList(tools.ToolDefinition) = .empty;
        for (base.external) |def| if (!config.disabled(def.name)) try external.append(a, def);
        try @import("../codemode/catalog.zig").enable(&result, a, external.items);
    }
    result.binding = base.binding;
    return result;
}

const names = [_]Text{ "read", "write", "edit", "grep", "glob", "shell", "execute" };
pub const Declared = struct {
    present: [names.len]bool = @splat(false),
    definitions: [names.len]tools.ToolDefinition = undefined,
    len: usize = 0,

    pub fn frozen(self: *const Declared) []const tools.ToolDefinition {
        return self.definitions[0..self.len];
    }

    fn index(name: Text) ?usize {
        for (names, 0..) |key, i| if (std.mem.eql(u8, key, name)) return i;
        return null;
    }

    pub fn apply(self: *Declared, system: msg.SystemMessage) void {
        var defs: [names.len]?tools.ToolDefinition = @splat(null);
        for (self.frozen()) |def| defs[index(def.name).?] = def;
        for (system.tools_removed) |name| {
            if (index(name)) |i| defs[i] = null;
        }
        for (system.tools_added) |def| {
            if (index(def.name)) |i| defs[i] = def;
        }
        self.len = 0;
        for (defs, 0..) |def, i| {
            self.present[i] = def != null;
            if (def) |value| {
                self.definitions[self.len] = value;
                self.len += 1;
            }
        }
    }
};

pub fn declaration(th: anytype, a: A, system: projection.System, first: bool) !?msg.Message {
    const sections = try system.delta(a, th.caps.system, first);
    var added: std.ArrayList(tools.ToolDefinition) = .empty;
    var removed: std.ArrayList(Text) = .empty;
    for (th.available().definitions) |def| {
        if (!first and th.caps.declared.present[Declared.index(def.name).?]) continue;
        // Direct tool names and descriptions are static. Schemas belong to the catalog.
        var copy = def;
        copy.input_schema = try tools.cloneJson(a, def.input_schema);
        try added.append(a, copy);
    }
    if (!first) for (names, th.caps.declared.present) |name, present| {
        if (present and th.available().lookup(name, false) == null) try removed.append(a, name);
    };
    if (!first and sections.len == 0 and added.items.len == 0 and removed.items.len == 0) return null;
    return .{ .system = .{ .content = if (first) th.settings.instructions else null, .sections = sections, .tools_added = added.items, .tools_removed = removed.items } };
}
