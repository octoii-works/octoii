//! Shared model tool descriptions and Code Mode discovery metadata (RFC-0003).
const std = @import("std");
const ev = @import("events.zig");
const json = std.json;
const V = json.Value;
const Allocator = std.mem.Allocator;
const eq = std.mem.eql;

pub fn description(comptime name: []const u8, comptime script: bool) []const u8 {
    return switch (comptime @import("root.zig").BuiltinTool.fromName(name).?) {
        .read => if (script)
            "Read a file. Use structuredContent.text and .version (32-hex FileVersion). For an image, pass structuredContent to image() to include it in the result."
        else
            "Read text, an image, or a history reference (history://<seq> or blob://<seq>). Keep the 32-hex version for edits. For large files follow next_offset or locate a line with grep.",
        .write => "Create a file (condition='missing') or replace its content (condition='version' with read version, or condition='any'). Prefer edit for local changes. On VersionConflict read again first.",
        .edit => "Replace one unique, exact passage. Include nearby lines to disambiguate. Pass the exact 32-hex version from read; re-read on VersionConflict.",
        .grep => "Find matching lines in text files. Narrow the scope with path and include. Follow nextOffset for more matches (offset starts at 0).",
        .glob => "Find file paths by name or extension. Use ** for recursive paths, e.g. src/**/*.{ts,tsx}. Follow nextOffset for another page (offset starts at 0).",
        .shell => if (script)
            "Run a command for builds and tests. Inspect structuredContent.exitCode and .outputPath. Nonzero exits throw with exitCode and any outputPath."
        else
            "Run a build, test or other command. Prefer dedicated file tools for reading, searching and edits. Quote paths with spaces. For long output, inspect the tail and use grep or read on output_path instead of rerunning.",
        .execute => "Run an async JavaScript function body for multi-step work. Await tools.read({path}) and inspect structuredContent. Use tools.search() and tools.describe(name) to discover tools, tools[name](args) to call them. Return only the needed data. No imports or recursive execute.",
    };
}

fn fieldHelp(comptime Args: type, comptime name: []const u8) []const u8 {
    if (comptime eq(u8, name, "path")) return if (Args == ev.Grep or Args == ev.Glob) "File or directory to search. Defaults to the working directory." else "File path relative to the working directory or absolute.";
    if (comptime eq(u8, name, "offset")) return if (Args == ev.Read) "First line, starting at 1. Omit for images." else "Number of matches to skip, starting at 0.";
    if (comptime eq(u8, name, "limit")) return if (Args == ev.Read) "Maximum lines, default 2000. Omit for images." else "Maximum matches, default 100.";
    if (comptime eq(u8, name, "condition")) return "Write precondition: 'missing' to create, 'version' to replace matching version, or 'any' to overwrite unconditionally. Defaults to 'missing'.";
    if (comptime eq(u8, name, "version")) return if (Args == ev.Write) "32-char lowercase hex FileVersion from read. Required when condition is 'version'; omit otherwise." else "32-char lowercase hex FileVersion from read. Never guess it.";
    if (comptime eq(u8, name, "content")) return "Complete file contents, including final newline if desired.";
    if (comptime eq(u8, name, "old")) return "Nonempty text copied verbatim, including indentation.";
    if (comptime eq(u8, name, "new")) return "Replacement text. Use an empty string to delete the passage.";
    if (comptime eq(u8, name, "pattern")) return if (Args == ev.Glob) "Glob pattern matched against paths." else "Regular expression, or plain text with literal enabled.";
    if (comptime eq(u8, name, "include")) return "Glob selecting files, e.g. *.zig. Defaults to **.";
    if (comptime eq(u8, name, "hidden")) return "Include dotfiles and hidden directories. Defaults to false.";
    if (comptime eq(u8, name, "literal")) return "Match the pattern as plain text. Defaults to false.";
    if (comptime eq(u8, name, "ignoreCase")) return "Ignore ASCII case. Defaults to false.";
    if (comptime eq(u8, name, "command")) return "Command string executed in the working directory.";
    if (comptime eq(u8, name, "timeoutMs")) return "Deadline in milliseconds. Defaults to 120000.";
    if (comptime eq(u8, name, "code")) return "JavaScript body with await and explicit return. Use Promise.all for independent reads.";
    @compileError("Missing parameter description for " ++ name);
}

pub fn schema(arena: Allocator, comptime Args: type) !V {
    var properties: V = .{ .object = .empty };
    var required: V = .{ .array = json.Array.init(arena) };
    const info = @typeInfo(Args).@"struct";
    inline for (info.field_names, info.field_types, info.field_attrs) |name, T, attrs| {
        var spec: V = .{ .object = .empty };
        const kind = if (T == []const u8 or T == ev.FileVersion or T == ?ev.FileVersion or T == ev.WriteCondition)
            "string"
        else if (T == bool)
            "boolean"
        else
            "integer";
        try spec.object.put(arena, "type", .{ .string = kind });
        try spec.object.put(arena, "description", .{ .string = fieldHelp(Args, name) });
        if (comptime T == ev.WriteCondition) {
            var variants = json.Array.init(arena);
            for ([_][]const u8{ "missing", "any", "version" }) |v| try variants.append(.{ .string = v });
            try spec.object.put(arena, "enum", .{ .array = variants });
        }
        if (comptime eq(u8, name, "offset") or eq(u8, name, "limit") or eq(u8, name, "timeoutMs")) {
            const zero = Args != ev.Read and eq(u8, name, "offset");
            try spec.object.put(arena, "minimum", .{ .integer = if (zero) 0 else 1 });
            if (comptime eq(u8, name, "limit")) try spec.object.put(arena, "maximum", .{ .integer = if (Args == ev.Read) 2000 else 200 });
            if (comptime eq(u8, name, "timeoutMs")) try spec.object.put(arena, "maximum", .{ .integer = 600000 });
        }
        try properties.object.put(arena, name, spec);
        if (attrs.defaultValue(T) == null) try required.array.append(.{ .string = name });
    }
    var result: V = .{ .object = .empty };
    try result.object.put(arena, "type", .{ .string = "object" });
    try result.object.put(arena, "properties", properties);
    try result.object.put(arena, "required", required);
    try result.object.put(arena, "additionalProperties", .{ .bool = false });
    return result;
}
