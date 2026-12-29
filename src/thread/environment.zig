//! Build a candidate without modifying live capabilities or the previous declaration.
const std = @import("std");
const Env = @import("../env.zig").ExecutionEnv;
const tools = @import("../tools.zig");
const msg = @import("../message.zig");
const projection = @import("../context.zig");
const discovery = @import("../env/discovery.zig");
const ids = @import("../ids.zig");
const Arena = std.heap.ArenaAllocator;
const A = std.mem.Allocator;
const Text = []const u8;

pub const Candidate = struct {
    arena: Arena,
    env: ?Env,
    catalog: tools.Catalog,
    ticket: ids.Ticket,
};

pub fn catalogFor(th: anytype, a: A, env: ?Env, code: bool, external: []const tools.ToolDefinition) !tools.Catalog {
    var catalog: tools.Catalog = if (env) |e| try tools.Catalog.init(a, e, th.hooks) else .{};
    if (th.disabled_tools.len != 0) {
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
    if (code and !disabled(th, "execute")) try @import("../codemode/catalog.zig").enable(&catalog, a, external);
    return catalog;
}

fn disabled(th: anytype, name: Text) bool {
    for (th.disabled_tools) |s| if (std.mem.eql(u8, s, name)) return true;
    return false;
}

pub fn install(th: anytype, candidate: *Candidate, materials: discovery.Materials) !void {
    const a = candidate.arena.allocator();
    var system = if (candidate.env) |e| try projection.System.initial(a, e, candidate.catalog, materials) else projection.System{ .codemode = candidate.catalog.code_prompt };
    try system.render(a, th.instructions);
    if (th.registry) |*old| old.deinit();
    th.registry = null;
    th.environment_arena.deinit();
    th.environment_arena = candidate.arena;
    th.catalog = candidate.catalog;
    th.env = candidate.env;
    th.ready_system = system;
    th.refresh = false;
}

// A history entry must outlive both the environment and the external registry.
pub fn copySystem(a: A, source: projection.System) !projection.System {
    var result = source;
    inline for (@typeInfo(projection.System).@"struct".field_names) |name| {
        if (@field(source, name)) |value| @field(result, name) = try a.dupe(u8, value);
    }
    return result;
}

const names = [_]Text{ "read", "write", "edit", "grep", "glob", "shell", "execute" };
pub const Declared = struct {
    present: [names.len]bool = @splat(false),

    fn index(name: Text) ?usize {
        for (names, 0..) |key, i| if (std.mem.eql(u8, key, name)) return i;
        return null;
    }

    pub fn apply(self: *Declared, system: msg.SystemMessage) void {
        for (system.tools_removed) |name| {
            if (index(name)) |i| self.present[i] = false;
        }
        for (system.tools_added) |def| {
            if (index(def.name)) |i| self.present[i] = true;
        }
    }
};

pub fn declaration(th: anytype, a: A, system: projection.System, first: bool) !?msg.Message {
    const sections = try system.delta(a, th.system, first);
    var added: std.ArrayList(tools.ToolDefinition) = .empty;
    var removed: std.ArrayList(Text) = .empty;
    for (th.catalog.definitions) |def| {
        if (!first and th.declared.present[Declared.index(def.name).?]) continue;
        // Direct tool names and descriptions are static. Schemas belong to the catalog.
        var copy = def;
        copy.input_schema = try tools.cloneJson(a, def.input_schema);
        try added.append(a, copy);
    }
    if (!first) for (names, th.declared.present) |name, present| {
        if (present and th.catalog.lookup(name, false) == null) try removed.append(a, name);
    };
    if (!first and sections.len == 0 and added.items.len == 0 and removed.items.len == 0) return null;
    return .{ .system = .{ .content = if (first) th.instructions else null, .sections = sections, .tools_added = added.items, .tools_removed = removed.items } };
}
