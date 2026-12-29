//! Serializable tool declarations, independent of their host bindings.
const Json = @import("std").json.Value;

pub const ExecutionMode = enum { sequential, parallel };
pub const Replay = enum { safe, unsafe };
pub const ToolStatus = enum { completed, failed, cancelled, interrupted };

pub const ToolDefinition = struct {
    name: []const u8,
    description: []const u8,
    /// Host-supplied label shared by all visible tools in this namespace.
    namespace_description: ?[]const u8 = null,
    guidelines: []const []const u8 = &.{},
    input_schema: Json,
    output_schema: ?Json = null,
    execution_mode: ExecutionMode = .sequential,
    replay: Replay = .unsafe,
    /// Opaque host identity for external dispatch. Excluded from discovery.
    source: ?[]const u8 = null,
};

pub fn validNamespaceDescription(label: []const u8) bool {
    if (label.len > 512 or !std.unicode.utf8ValidateSlice(label)) return false;
    for (label) |ch| if (ch < 32 or ch == 127) return false;
    return true;
}

const std = @import("std");
const env = @import("env.zig");
const ids = @import("ids.zig");
const msg = @import("message.zig");
const wire = @import("message/wire.zig");
const search = @import("tools/search.zig");
const edit = @import("tools/edit.zig");
const Allocator = std.mem.Allocator;
const Io = std.Io;

pub const Builtin = enum {
    read,
    write,
    edit,
    grep,
    glob,
    shell,

    pub fn replay(self: Builtin) Replay {
        return switch (self) {
            .read, .grep, .glob => .safe,
            else => .unsafe,
        };
    }
    pub fn available(self: Builtin, e: env.ExecutionEnv) bool {
        return switch (self) {
            .write, .edit => e.fs.write != null,
            .shell => e.shell != null,
            else => true,
        };
    }
};

pub const Arguments = union(Builtin) {
    read: struct { path: []const u8, offset: ?u32 = null, limit: ?u16 = null },
    write: struct { path: []const u8, content: []const u8 },
    edit: struct { path: []const u8, edits: []const edit.Edit },
    grep: search.Grep,
    glob: search.Glob,
    shell: struct { command: []const u8, cwd: ?[]const u8 = null, timeout: ?u64 = null },
};
pub const Invocation = struct { ticket: ids.Ticket, name: []const u8, arguments: Json };
pub const ToolResult = struct {
    ticket: ids.Ticket,
    timestamp: u64,
    status: ToolStatus,
    output: []const msg.Content,
    structured_output: ?Json = null,
    details: ?Json = null,
    diagnostics: []const msg.Diagnostic = &.{},
    usage: ?@import("model.zig").Usage = null,
    // The host publishes this attachment under the digest in output.
    image_bytes: ?[]const u8 = null,
};

pub fn decode(a: Allocator, name: []const u8, value: Json) !Arguments {
    if (value != .object) return error.InvalidArguments;
    _ = try jsonSize(value);
    const kind = std.meta.stringToEnum(Builtin, name) orelse return error.UnknownTool;
    const args: Arguments = switch (kind) {
        inline else => |tag| blk: {
            const T = @FieldType(Arguments, @tagName(tag));
            const data = try wire.read(T, a, value);
            if (@hasField(T, "path") and (data.path.len == 0 or data.path.len > 4096 or std.mem.findScalar(u8, data.path, 0) != null or std.mem.startsWith(u8, data.path, "file://"))) return error.InvalidPath;
            break :blk @unionInit(Arguments, @tagName(tag), data);
        },
    };
    switch (args) {
        .read => |r| if (r.offset == 0 or r.limit == 0 or (r.limit orelse 1) > 2000) return error.InvalidPage,
        inline .grep, .glob => |q| if (q.limit == 0 or q.limit > 200 or q.pattern.len == 0 or q.pattern.len > 1024) return error.InvalidPage,
        .edit => |e| {
            if (e.edits.len == 0 or e.edits.len > 128) return error.InvalidEdit;
            for (e.edits) |item| if (item.old.len == 0) return error.InvalidEdit;
        },
        .shell => |s| if (s.command.len == 0 or s.timeout == 0 or std.mem.findScalar(u8, s.command, 0) != null) return error.InvalidCommand,
        .write => {},
    }
    return args;
}

fn content(a: Allocator, text: []const u8) ![]const msg.Content {
    return a.dupe(msg.Content, &.{.{ .text = .{ .text = text } }});
}

fn failure(a: Allocator, r: *ToolResult, reason: []const u8) !void {
    r.status = .failed;
    r.structured_output = null;
    r.output = try content(a, reason);
    r.diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .message = reason }});
}

fn structured(a: Allocator, data: anytype) !Json {
    const bytes = try std.json.Stringify.valueAlloc(a, data, .{ .emit_null_optional_fields = false });
    return std.json.parseFromSliceLeaky(Json, a, bytes, .{});
}

/// Run outside Thread.step. All result buffers belong to the operation arena.
pub fn execute(e: env.ExecutionEnv, io: Io, a: Allocator, call: Invocation, timestamp: u64) !ToolResult {
    return executeWithProgress(e, io, a, call, timestamp, null);
}

const ProgressSink = @import("env/shell.zig").Progress;
pub fn executeWithProgress(e: env.ExecutionEnv, io: Io, a: Allocator, call: Invocation, timestamp: u64, sink: ?ProgressSink) !ToolResult {
    var result = ToolResult{ .ticket = call.ticket, .timestamp = timestamp, .status = .completed, .output = &.{} };
    run(e, io, a, call, &result, sink) catch |err| switch (err) {
        error.OutOfMemory, error.Canceled => return err,
        else => try failure(a, &result, @errorName(err)),
    };
    return result;
}

const shell_api = @import("env/shell.zig");
const capture = @import("env/output.zig");
const shell_footer = 128;

// The executor seals the full log. Check the consumer's view of its size,
// readable tail and EOF without transferring the whole file back over a remote FS.
fn checkShellLog(e: env.ExecutionEnv, io: Io, a: Allocator, result: shell_api.ExecResult) !void {
    const path = result.full_output_path orelse {
        if (result.truncated or result.saved != null) return error.OutputUnavailable;
        return;
    };
    if (!std.mem.eql(u8, try e.resolve(a, path), path)) return error.InvalidPath;
    const info = try e.fs.stat(e.fs.context, io, path);
    if (info.kind != .file or info.size != result.total_bytes or info.size > capture.default_file_limit)
        return error.InvalidOutput;
    const file = try e.fs.openFile(io, a, path);
    defer file.close(io);
    var buf: [4097]u8 = undefined;
    const binary = result.output.len == 0 or std.mem.eql(u8, result.output, "[Binary output omitted]");
    const n: usize = if (binary) @intCast(@min(info.size, 1)) else @min(result.output.len, buf.len - 1);
    if (n > info.size or try file.read(io, info.size - n, buf[0 .. n + 1]) != n) return error.InvalidOutput;
    if (!binary and !std.mem.endsWith(u8, result.output, buf[0..n])) return error.InvalidOutput;
}

fn shellRange(buf: []u8, result: shell_api.ExecResult) ![]const u8 {
    if (!result.truncated) return "";
    const data = result.output;
    if (data.len == 0 or std.mem.eql(u8, data, "[Binary output omitted]")) return ", truncated";
    const count = std.mem.countScalar(u8, data, '\n') + @as(usize, @intFromBool(data[data.len - 1] != '\n'));
    if (count > result.total_lines) return ", truncated";
    return std.fmt.bufPrint(buf, ", truncated, lines {d}-{d}", .{ result.total_lines - count + 1, result.total_lines });
}

fn run(e: env.ExecutionEnv, io: Io, a: Allocator, call: Invocation, r: *ToolResult, sink: ?ProgressSink) !void {
    const args = try decode(a, call.name, call.arguments);
    const kind = std.meta.activeTag(args);
    if (!kind.available(e)) return error.Unavailable;
    switch (args) {
        .read => |input| {
            const path = try e.resolve(a, input.path);
            const data = try @import("tools/read.zig").run(e, io, a, path, input.offset, input.limit);
            r.details = try structured(a, .{ .path = path, .fsId = e.fs.id });
            if (data == .image) {
                const image = data.image;
                var digest: [32]u8 = undefined;
                std.crypto.hash.Blake3.hash(image.data, &digest, .{});
                const hex = std.fmt.bytesToHex(digest, .lower);
                const blob = try a.dupe(u8, &hex);
                r.output = try a.dupe(msg.Content, &.{.{ .image = .{ .blob = blob, .mime_type = image.format.mimeType(), .width = image.width, .height = image.height } }});
                r.image_bytes = image.data;
                r.structured_output = try structured(a, .{ .image = blob });
                return;
            }
            const text = data.page.text;
            const next = data.page.next;
            if (data.page.omitted) |bytes| {
                const note = try std.fmt.allocPrint(a, "Line {d} omitted ({d} bytes).", .{ input.offset orelse 1, bytes });
                r.diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .warn, .message = note }});
            }
            r.output = try content(a, if (next) |n| try std.fmt.allocPrint(a, "{s}\n[nextOffset={d}]", .{ text, n }) else text);
            r.structured_output = try structured(a, .{ .text = text, .nextOffset = next });
        },
        .write, .edit => {
            const path = try e.resolve(a, if (args == .edit) args.edit.path else args.write.path);
            try e.fs.mutex.lock(io);
            defer e.fs.mutex.unlock(io);
            const bytes = if (args == .write) args.write.content else blk: {
                const original = try e.fs.readAll(io, a, path, 8 * 1024 * 1024);
                switch (try edit.apply(a, original, args.edit.edits)) {
                    .success => |data| break :blk data,
                    .failure => |problem| return failure(a, r, switch (problem) {
                        .missing => |i| try std.fmt.allocPrint(a, "edits[{d}] not found. Read the file and check whitespace.", .{i}),
                        .ambiguous => |m| try std.fmt.allocPrint(a, "edits[{d}] matched {d} times. Include more context.", .{ m.index, m.count }),
                        .overlap => |m| try std.fmt.allocPrint(a, "edits[{d}] overlaps edits[{d}].", .{ m.first, m.second }),
                    }),
                }
            };
            const n = if (args == .write) bytes.len else args.edit.edits.len;
            r.output = try content(a, if (args == .write) try std.fmt.allocPrint(a, "Wrote {d} bytes.", .{n}) else try std.fmt.allocPrint(a, "Applied {d} edits.", .{n}));
            r.structured_output = .{ .integer = @intCast(n) };
            r.details = try structured(a, .{ .path = path, .fsId = e.fs.id });
            try e.fs.write.?(e.fs.context, io, path, bytes);
        },
        .grep, .glob => {
            const data = try search.run(a, io, e, if (args == .glob) .{ .glob = args.glob } else .{ .grep = args.grep });
            r.output = try content(a, data);
            r.structured_output = try std.json.parseFromSliceLeaky(Json, a, data, .{});
        },
        .shell => |cmd| {
            // Reserve one status line so the generic Thread preview does not
            // silently drop the first lines of an otherwise complete result.
            var result = try e.shell.?.exec(io, a, .{ .shell = cmd.command }, .{
                .cwd = try e.resolve(a, cmd.cwd orelse "."),
                .timeout_ms = cmd.timeout,
                .max_output_bytes = capture.max_bytes - shell_footer,
                .max_output_lines = capture.max_lines - 1,
            }, sink);
            r.status = switch (result.termination) {
                .exited => if (result.exit_code == 0) .completed else .failed,
                .cancelled => .cancelled,
                else => .failed,
            };
            if (result.output_error == null) checkShellLog(e, io, a, result) catch |err| switch (err) {
                error.Canceled, error.OutOfMemory => return err,
                else => result.output_error = @errorName(err),
            };
            const path = if (result.output_error == null) result.full_output_path else null;
            const budget = capture.max_bytes - shell_footer - (if (path) |p| p.len else 0);
            const start = capture.tailStart(result.output, budget, capture.max_lines - 1, true);
            var visible = result;
            visible.output = result.output[start..];
            visible.truncated = start != 0 or result.truncated;
            var range_buf: [80]u8 = undefined;
            const status = try std.fmt.allocPrint(a, "{s}{s}[{s}, exit={?d}{s}]{s}{s}", .{
                visible.output,
                if (std.mem.endsWith(u8, visible.output, "\n")) "" else "\n",
                @tagName(result.termination),
                result.exit_code,
                try shellRange(&range_buf, visible),
                if (path != null) " " else if (result.output_error != null) " Full output unavailable." else "",
                path orelse "",
            });
            r.output = try content(a, status);
            var value = try structured(a, .{ .output = result.output, .truncated = result.truncated, .fullOutputPath = path });
            try value.object.put(a, "exitCode", if (result.exit_code) |n| .{ .integer = n } else .null);
            r.structured_output = value;
            r.details = try structured(a, .{ .durationMs = result.duration_ms, .totalBytes = result.total_bytes, .totalLines = result.total_lines, .signal = result.signal, .termination = result.termination });
            if (result.output_error == null) if (result.saved) |file| {
                const details = &r.details.?.object;
                try details.put(a, "shellId", .{ .string = try a.dupe(u8, &std.fmt.bytesToHex(file.id, .lower)) });
                try details.put(a, "blob", .{ .string = try a.dupe(u8, &std.fmt.bytesToHex(file.digest, .lower)) });
                try details.put(a, "fullOutputPath", .{ .string = result.full_output_path orelse return error.InvalidOutput });
            };
            if (result.output_error) |err| r.diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .warn, .code = "output_unavailable", .message = err }});
        },
    }
}

pub const Hooks = struct { before_tool_call: bool = false, after_tool_call: bool = false };
pub const Progress = struct { ticket: ids.Ticket, output: []const u8 };
pub const HookAction = union(enum) { proceed: ?Json, skip: []const u8, failed: []const u8 };
pub const HookResolution = struct { ticket: ids.Ticket, timestamp: u64, action: HookAction };
pub const ToolResultPatch = struct {
    output: ?[]const msg.Content = null,
    structured_output: ?Json = null,
    diagnostics: ?[]const msg.Diagnostic = null,
    details: ?Json = null,
};
/// An empty patch approves the result. Null reports a failed transformation.
pub const Transformed = struct { ticket: ids.Ticket, timestamp: u64, patch: ?ToolResultPatch };
pub const Hook = struct {
    phase: enum { before, after },
    parent: ?ids.CallId = null,
    call: Invocation,
    result: ?msg.ToolResultMessage = null,
    structured_output: ?Json = null,
};
/// Only the admitted prefix occupies slots. Finished slots hold the final
/// projection instead of a second copy of the invocation and host result.
pub const Reads = struct {
    pub const limit = 8;
    pub const Slot = union(enum) { open: Frame, done: msg.ToolResultMessage };
    slots: []const Slot,
    instructions: ?[]const u8 = null,
    cancelling: bool = false,

    pub fn target(self: Reads, ticket: ids.Ticket) ?Frame {
        for (self.slots) |slot| if (slot == .open) {
            const f = slot.open;
            if (std.meta.eql(f.ticket, ticket) or (f.discovery != null and std.meta.eql(f.discovery.?, ticket))) return f;
        };
        return null;
    }
};

pub const Stage = enum { binding_before, binding, before, checking, running, reading, after, script };
pub const Frame = struct {
    ticket: ids.Ticket,
    name: []const u8,
    arguments: Json,
    stage: Stage,
    script: ?@import("codemode.zig").Script = null,
    discovery: ?ids.Ticket = null,
    instructions: ?[]const u8 = null,
    cancelling: bool = false,
    replay: Replay,
    result: ?msg.ToolResultMessage = null,
    structured_output: ?Json = null,

    pub fn waitingBinding(self: Frame) bool {
        return self.stage == .binding_before or self.stage == .binding;
    }

    pub fn hook(self: Frame, parent: ?ids.CallId) Hook {
        return .{
            .phase = switch (self.stage) {
                .before => .before,
                .after => .after,
                else => unreachable,
            },
            .parent = parent,
            .call = self.invocation(),
            .result = self.result,
            .structured_output = self.structured_output,
        };
    }

    pub fn invocation(self: Frame) Invocation {
        return .{ .ticket = self.ticket, .name = self.name, .arguments = self.arguments };
    }
};

pub fn jsonSize(value: Json) !usize {
    var remaining: usize = 16384;
    try wire.checkJson(value, 0, &remaining);
    var scratch: [256]u8 = undefined;
    var count = Io.Writer.Discarding.init(&scratch);
    try std.json.Stringify.value(value, .{}, &count.writer);
    if (count.fullCount() > 1024 * 1024) return error.MessageTooLarge;
    return @intCast(count.fullCount());
}

pub fn cloneJson(a: Allocator, value: Json) !Json {
    _ = try jsonSize(value);
    const bytes = try std.json.Stringify.valueAlloc(a, value, .{});
    return std.json.parseFromSliceLeaky(Json, a, bytes, .{ .parse_numbers = false });
}

pub const Catalog = struct {
    external: []const ToolDefinition = &.{},
    directory: []const u8 = "[]",
    code_prompt: ?[]const u8 = null,

    definitions: []const ToolDefinition = &.{},
    binding: ?[]const u8 = null,

    pub fn lookup(self: Catalog, name: []const u8, nested: bool) ?ToolDefinition {
        if (nested and std.mem.eql(u8, name, "execute")) return null;
        for (self.definitions) |d| if (std.mem.eql(u8, d.name, name)) return d;
        if (nested) for (self.external) |d| {
            if (std.mem.eql(u8, d.name, name)) return d;
        };
        return null;
    }
    pub fn find(self: Catalog, name: []const u8) ?Builtin {
        for (self.definitions) |definition| if (std.mem.eql(u8, name, definition.name)) return std.meta.stringToEnum(Builtin, name);
        return null;
    }
    pub fn init(a: Allocator, e: env.ExecutionEnv, hooks: Hooks) !Catalog {
        var defs: std.ArrayList(ToolDefinition) = .empty;
        inline for (comptime std.meta.tags(Builtin)) |kind| {
            if (kind.available(e)) {
                const safe = kind.replay() == .safe;
                try defs.append(a, .{
                    .name = @tagName(kind),
                    .replay = kind.replay(),
                    .execution_mode = if (safe) .parallel else .sequential,
                    .description = switch (kind) {
                        .read => "Read a text file or image. Text reads support pagination.",
                        .write => "Create a file or replace its entire contents.",
                        .edit => "Replace one or more unique, non-overlapping passages. Match whitespace exactly except for LF and CRLF differences.",
                        .grep => "Search file contents using a regular expression or literal text. Returns matching lines with paths and line numbers.",
                        .glob => "Find files by path pattern. Use ** for recursive matching.",
                        .shell => "Run a shell command in the specified or current working directory. Returns the exit code and combined output. Large results show the tail and a full log path when available.",
                    },
                    .guidelines = switch (kind) {
                        .read => &.{"Read relevant code before modifying it."},
                        .write => &.{"Use write for new files and complete rewrites."},
                        .edit => &.{ "Prefer edit for targeted changes.", "Batch independent changes to the same file in one call." },
                        .shell => &.{ "Prefer dedicated file tools over shell commands when available.", "Inspect saved output instead of rerunning commands." },
                        else => &.{},
                    },
                    .input_schema = try schema(a, @FieldType(Arguments, @tagName(kind))),
                });
            }
        }
        const bytes = try std.json.Stringify.valueAlloc(a, .{ e.fs.id, e.fs.path_style, e.cwd, e.root, e.home, e.fs.write != null, if (e.shell) |sh| sh.binding else null, if (e.shell) |sh| sh.name else null, hooks }, .{});
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(bytes, &digest, .{});
        return .{ .definitions = defs.items, .binding = try a.dupe(u8, &std.fmt.bytesToHex(digest, .lower)) };
    }
};

pub fn schema(a: Allocator, comptime T: type) !Json {
    if (T == []const u8) return structured(a, .{ .type = "string" });
    return switch (@typeInfo(T)) {
        .optional => |opt| blk: {
            var inner = try schema(a, opt.child);
            const tag = inner.object.getPtr("type").?;
            var types = std.json.Array.init(a);
            try types.append(tag.*);
            try types.append(.{ .string = "null" });
            tag.* = .{ .array = types };
            break :blk inner;
        },
        .int => structured(a, .{ .type = "integer" }),
        .bool => structured(a, .{ .type = "boolean" }),
        .pointer => |ptr| structured(a, .{ .type = "array", .items = try schema(a, ptr.child) }),
        .@"struct" => |info| blk: {
            var properties: Json = .{ .object = .empty };
            var required: std.ArrayList([]const u8) = .empty;
            inline for (info.field_names, info.field_types, info.field_attrs) |field, Child, attrs| {
                const name = comptime wire.key(field);
                var property = try schema(a, Child);
                const hint: ?[]const u8 = if (comptime std.mem.eql(u8, field, "offset"))
                    (if (T == @FieldType(Arguments, "read")) "First line, starting at 1." else "Number of matches to skip, starting at 0.")
                else if (comptime std.mem.eql(u8, field, "limit"))
                    (if (T == @FieldType(Arguments, "read")) "Maximum lines, default and maximum 2000." else "Maximum results, default 100, maximum 200.")
                else if (comptime std.mem.eql(u8, field, "timeout")) "Positive milliseconds. Omit for no tool timeout." else if (comptime std.mem.eql(u8, field, "cwd")) "Working directory for this command only." else null;
                if (hint) |text| try property.object.put(a, "description", .{ .string = text });
                if (comptime std.mem.eql(u8, field, "limit") or std.mem.eql(u8, field, "timeout") or std.mem.eql(u8, field, "offset")) {
                    const read = T == @FieldType(Arguments, "read");
                    const zero_based = !read and std.mem.eql(u8, field, "offset");
                    try property.object.put(a, "minimum", .{ .integer = if (zero_based) 0 else 1 });
                    if (comptime std.mem.eql(u8, field, "limit"))
                        try property.object.put(a, "maximum", .{ .integer = if (read) 2000 else 200 });
                }
                try properties.object.put(a, name, property);
                if (comptime attrs.defaultValue(Child) == null) try required.append(a, name);
            }
            break :blk structured(a, .{ .type = "object", .properties = properties, .required = required.items, .additionalProperties = false });
        },
        else => @compileError("unsupported schema type"),
    };
}

test "image read delivers a resized PNG and stable content reference" {
    const t = std.testing;
    var fs: @import("env/memory.zig").MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const e: env.ExecutionEnv = .{ .fs = fs.interface("image-test"), .cwd = "/" };
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    try e.fs.write.?(e.fs.context, t.io, "/example", @embedFile("codec/fixtures/red.jpg"));
    const call: Invocation = .{ .ticket = .{ .id = try ids.CallId.parse("1") }, .name = "read", .arguments = try structured(a, .{ .path = "example" }) };
    const output = try execute(e, t.io, a, call, 0);
    try t.expectEqual(.completed, output.status);
    const image = output.output[0].image;
    try t.expectEqual(1568, image.width);
    try t.expectEqualStrings("image/png", image.mime_type);
    var hash: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(output.image_bytes.?, &hash, .{});
    try t.expectEqualStrings(&std.fmt.bytesToHex(hash, .lower), image.blob);
}

test "fuzz bounded argument decoding" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            const a = arena.allocator();
            var buf: [1024]u8 = undefined;
            const data = buf[0..smith.slice(&buf)];
            wire.checkJsonBounds(a, data, 1024, 1024) catch return;
            const json = std.json.parseFromSliceLeaky(Json, a, data, .{}) catch return;
            for (std.meta.tags(Builtin)) |kind| _ = decode(a, @tagName(kind), json) catch continue;
        }
    }.check, .{});
}

test "required nullable and defaulted tool parameters share wire names and exact limits" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const Params = struct {
        item_count: ?u8,
        page_size: u8 = 17,
        include_notes: ?bool = null,
    };
    const spec = (try schema(a, Params)).object;
    try t.expect(!spec.get("additionalProperties").?.bool);
    const required = spec.get("required").?.array.items;
    try t.expectEqual(1, required.len);
    try t.expectEqualStrings("itemCount", required[0].string);
    const props = spec.get("properties").?.object;
    try t.expectEqualStrings("integer", props.get("pageSize").?.object.get("type").?.string);
    for ([_][]const u8{ "itemCount", "includeNotes" }, [_][]const u8{ "integer", "boolean" }) |field, kind| {
        const types = props.get(field).?.object.get("type").?.array.items;
        try t.expectEqual(2, types.len);
        try t.expectEqualStrings(kind, types[0].string);
        try t.expectEqualStrings("null", types[1].string);
    }
    for ([_]bool{ false, true }) |parse_numbers| {
        const opts: std.json.ParseOptions = .{ .parse_numbers = parse_numbers };
        const defaults = try wire.read(Params, a, try std.json.parseFromSliceLeaky(Json, a,
            \\{"itemCount":null}
        , opts));
        try t.expectEqual(Params{ .item_count = null }, defaults);
        const limits = try wire.read(Params, a, try std.json.parseFromSliceLeaky(Json, a,
            \\{"itemCount":255,"pageSize":0,"includeNotes":false}
        , opts));
        try t.expectEqual(Params{ .item_count = 255, .page_size = 0, .include_notes = false }, limits);
        const Case = struct { json: []const u8, err: anyerror };
        for ([_]Case{
            .{ .json = "{}", .err = error.MissingField },
            .{ .json = "{\"itemCount\":null,\"unknown\":0}", .err = error.UnknownField },
            .{ .json = "{\"itemCount\":null,\"pageSize\":null}", .err = error.InvalidMessage },
            .{ .json = "{\"itemCount\":256}", .err = error.InvalidMessage },
            .{ .json = "{\"itemCount\":-1}", .err = error.InvalidMessage },
            .{ .json = "{\"itemCount\":\"42\"}", .err = error.InvalidMessage },
        }) |case| try t.expectError(case.err, wire.read(Params, a, try std.json.parseFromSliceLeaky(Json, a, case.json, opts)));
    }
}

test {
    _ = @import("tools/shell_tests.zig");
}
