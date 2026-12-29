//! Compile the directory once. Only execute and the built-ins are provider tools.
const std = @import("std");
const tools = @import("../tools.zig");
const Allocator = std.mem.Allocator;
const Text = []const u8;
const eql = std.mem.eql;

pub const Execute = struct { code: Text };
fn less(_: void, l: tools.ToolDefinition, r: tools.ToolDefinition) bool {
    return std.mem.lessThan(u8, l.name, r.name);
}
fn resultType(name: Text) Text {
    if (eql(u8, name, "read")) return "{ text: string, nextOffset?: number } | Image";
    if (eql(u8, name, "shell")) return "{ output: string, exitCode?: number, truncated: boolean, fullOutputPath?: string }";
    if (eql(u8, name, "glob")) return "{ paths: string[], nextOffset?: number }";
    if (eql(u8, name, "grep")) return "{ matches: unknown[], nextOffset?: number }";
    return "number";
}

pub fn enable(c: *tools.Catalog, a: Allocator, external: []const tools.ToolDefinition) !void {
    if (external.len > 1024) return error.DirectoryLimit;
    const defs = try a.alloc(tools.ToolDefinition, external.len);
    var labels: std.StringHashMapUnmanaged(Text) = .empty;
    defer labels.deinit(a);
    var budget: usize = 1024 * 1024;
    for (external, defs) |d, *out| {
        const dot = std.mem.findScalar(u8, d.name, '.') orelse return error.InvalidToolName;
        const ns = d.name[0..dot];
        if (dot == 0 or dot == d.name.len - 1 or d.name.len > 256 or std.meta.stringToEnum(tools.Builtin, ns) != null or eql(u8, ns, "execute") or !std.unicode.utf8ValidateSlice(d.name)) return error.InvalidToolName;
        for (d.name) |ch| if (ch < 32 or ch == 127) return error.InvalidToolName;
        if (d.input_schema != .object or (d.output_schema != null and d.output_schema.? != .object) or d.description.len > 32768 or !std.unicode.utf8ValidateSlice(d.description) or d.guidelines.len > 64) return error.InvalidToolDefinition;
        var n = d.name.len + d.description.len + try tools.jsonSize(d.input_schema);
        if (d.namespace_description) |raw| {
            if (!tools.validNamespaceDescription(raw)) return error.InvalidToolDefinition;
            const label = std.mem.trim(u8, raw, " ");
            if (label.len != 0) {
                const entry = try labels.getOrPut(a, ns);
                if (!entry.found_existing) {
                    n += label.len;
                    entry.value_ptr.* = try a.dupe(u8, label);
                } else if (!eql(u8, entry.value_ptr.*, label)) return error.InvalidToolDefinition;
            }
        }
        if (d.source) |source| {
            if (source.len == 0 or source.len > 256 or !std.unicode.utf8ValidateSlice(source)) return error.InvalidToolDefinition;
            n += source.len;
        }
        if (d.output_schema) |schema| n += try tools.jsonSize(schema);
        for (d.guidelines) |line| {
            if (line.len > 4096 or !std.unicode.utf8ValidateSlice(line)) return error.InvalidToolDefinition;
            n += line.len;
        }
        if (n > budget) return error.DirectoryLimit;
        budget -= n;
        out.* = d;
        out.name = try a.dupe(u8, d.name);
        if (d.source) |source| out.source = try a.dupe(u8, source);
        out.description = try a.dupe(u8, d.description);
        const hints = try a.alloc(Text, d.guidelines.len);
        for (hints, d.guidelines) |*hint, line| hint.* = try a.dupe(u8, line);
        out.guidelines = hints;
        out.input_schema = try tools.cloneJson(a, d.input_schema);
        if (d.output_schema) |s| out.output_schema = try tools.cloneJson(a, s);
    }
    std.mem.sort(tools.ToolDefinition, defs, {}, less);
    for (defs) |*d| d.namespace_description = labels.get(d.name[0..std.mem.findScalar(u8, d.name, '.').?]);
    c.external = defs;
    const all = try std.mem.concat(a, tools.ToolDefinition, &.{ c.definitions, defs });
    std.mem.sort(tools.ToolDefinition, all, {}, less);
    var prompt: std.ArrayList(u8) = .empty;
    try prompt.appendSlice(a, "Run JavaScript with top-level await in execute. Call tools with await tools.name(args). Use search({namespace, query, offset, limit}) or search(query) to find signatures. External tools are available only inside execute. Use text(value), image(handle), console.log or return for output. Use store(key, value), load(key), keys() for shared JSON. Store undefined to delete.");
    var names: std.ArrayList(u8) = .empty;
    var last: Text = "";
    var truncated = false;
    for (all, 0..) |item, i| {
        if (i != 0 and eql(u8, all[i - 1].name, item.name)) return error.DuplicateTool;
        if (std.mem.findScalar(u8, item.name, '.')) |dot| {
            const ns = item.name[0..dot];
            if (!eql(u8, ns, last)) {
                last = ns;
                if (truncated) continue;
                const label = item.namespace_description;
                const bytes = 3 + ns.len + (if (label) |value| 2 + value.len else 0);
                if (prompt.items.len + names.items.len + bytes + 128 > 384 * 1024) {
                    try names.appendSlice(a, "\nUse search() to find more namespaces.");
                    truncated = true;
                    continue;
                }
                try names.print(a, "\n- {s}", .{ns});
                if (label) |value| try names.print(a, ": {s}", .{value});
            }
        } else try prompt.print(a, "\n- tools.{s}(...) -> {s}", .{ item.name, resultType(item.name) });
    }
    if (names.items.len != 0) {
        try prompt.appendSlice(a, "\nNamespaces:");
        try prompt.appendSlice(a, names.items);
    }
    c.code_prompt = prompt.items;
    const Item = struct { contract: Text, name: Text, description: Text, input_schema: std.json.Value, output_schema: ?std.json.Value, builtinResult: ?Text };
    const entries = try a.alloc(Item, all.len);
    for (entries, all) |*entry, d| entry.* = .{ .contract = try fingerprint(a, d), .name = d.name, .description = d.description, .input_schema = d.input_schema, .output_schema = d.output_schema, .builtinResult = if (c.find(d.name) != null) resultType(d.name) else null };
    c.directory = try std.json.Stringify.valueAlloc(a, entries, .{ .emit_null_optional_fields = false });
    if (c.directory.len > 1024 * 1024) return error.DirectoryLimit;
    var hash = std.crypto.hash.Blake3.init(.{});
    hash.update("octoii.quickjs-ng.0.18.0.v1");
    hash.update(c.binding orelse "");
    // The VM binding covers built-ins only. Pin its wire fields so host
    // metadata for external tools cannot invalidate unrelated executions.
    hash.update("[");
    for (c.definitions, 0..) |d, i| {
        if (i != 0) hash.update(",");
        hash.update(try std.json.Stringify.valueAlloc(a, .{
            .name = d.name,
            .description = d.description,
            .guidelines = d.guidelines,
            .input_schema = d.input_schema,
            .output_schema = d.output_schema,
            .execution_mode = d.execution_mode,
            .replay = d.replay,
        }, .{}));
    }
    hash.update("]");
    var digest: [32]u8 = undefined;
    hash.final(&digest);
    c.binding = try a.dupe(u8, &std.fmt.bytesToHex(digest, .lower));
    c.definitions = try std.mem.concat(a, tools.ToolDefinition, &.{ c.definitions, &.{.{
        .name = "execute",
        .description = "Run an asynchronous JavaScript function body. Await tools and return only the result you need.",
        .input_schema = try tools.schema(a, Execute),
        .replay = .safe,
    }} });
}

fn fingerprint(a: Allocator, d: tools.ToolDefinition) !Text {
    const bytes = try std.json.Stringify.valueAlloc(a, .{ d.name, d.input_schema, d.output_schema, d.execution_mode, d.replay }, .{});
    var digest: [32]u8 = undefined;
    var hash = std.crypto.hash.Blake3.init(.{});
    hash.update(bytes);
    if (d.source) |source| hash.update(source);
    hash.final(&digest);
    return a.dupe(u8, &std.fmt.bytesToHex(digest, .lower));
}

pub fn declared(gpa: Allocator, directory: Text, name: Text) !bool {
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const metadata = try std.json.parseFromSliceLeaky([]const struct { name: Text }, scratch.allocator(), directory, .{ .ignore_unknown_fields = true });
    for (metadata) |item| if (eql(u8, item.name, name)) return true;
    return false;
}

// A changed description affects discovery in the next script only. Dispatch
// still requires the original source, input/output contract and execution policy.
pub fn compatible(gpa: Allocator, c: tools.Catalog, directory: Text, name: Text) !bool {
    const d = c.lookup(name, true) orelse return false;
    if (eql(u8, c.directory, directory)) return true;
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const a = scratch.allocator();
    const metadata = try std.json.parseFromSliceLeaky([]const struct { name: Text, contract: Text }, a, directory, .{ .ignore_unknown_fields = true });
    for (metadata) |item| if (eql(u8, item.name, name)) return eql(u8, item.contract, try fingerprint(a, d));
    return false;
}
