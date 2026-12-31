//! Minimal workspace heuristics extension (model-curated delta store).
//! Disabled by default; hosts opt in to expose tools.heuristics.* and preload
//! active entries into new Thread instructions without mutating the kernel.
const std = @import("std");
const builtin = @import("builtin");
const core = @import("octoii_core");
const tools = core.tools;
const msg = core.message;
const wire = core.wire;
const A = std.mem.Allocator;
const Io = std.Io;
const V = std.json.Value;
const Text = []const u8;
const eql = std.mem.eql;

pub const namespace = "heuristics";
pub const list_tool = "heuristics.list";
pub const update_tool = "heuristics.update";

pub const max_entries: usize = 32;
pub const max_text_bytes: usize = 240;
pub const max_ops: usize = 5;
pub const max_file_bytes: usize = 64 * 1024;
pub const format_version: u32 = 1;

pub const Entry = struct {
    id: Text,
    text: Text,
    updated: u64,
};

pub const Document = struct {
    version: u32 = format_version,
    next_id: u64 = 1,
    entries: []const Entry = &.{},
};

pub const Op = union(enum) {
    add: Text,
    edit: struct { id: Text, text: Text },
    drop: Text,
};

/// Storage backend abstraction. Hosts can swap the default atomic JSON file
/// store for SQLite or a remote service without changing tool semantics.
pub const Store = struct {
    context: *anyopaque,
    load_fn: *const fn (*anyopaque, Io, A) anyerror!Document,
    apply_fn: *const fn (*anyopaque, Io, A, []const Op, u64) anyerror!Document,
    clear_fn: *const fn (*anyopaque, Io) anyerror!void,

    pub fn load(self: Store, io: Io, a: A) !Document {
        return self.load_fn(self.context, io, a);
    }

    pub fn apply(self: Store, io: Io, a: A, ops: []const Op, timestamp: u64) !Document {
        return self.apply_fn(self.context, io, a, ops, timestamp);
    }

    pub fn clear(self: Store, io: Io) !void {
        return self.clear_fn(self.context, io);
    }
};

pub fn workspaceKey(workspace: Text) [32]u8 {
    var digest: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(workspace, &digest, .{});
    const hex = std.fmt.bytesToHex(digest[0..16], .lower);
    return hex;
}

pub fn validateId(id: Text) !void {
    if (id.len < 2 or id.len > 24 or id[0] != 'h') return error.InvalidHeuristicId;
    for (id[1..]) |c| if (c < '0' or c > '9') return error.InvalidHeuristicId;
}

pub fn validateText(raw: Text) !Text {
    const text = std.mem.trim(u8, raw, " \t");
    if (text.len == 0 or text.len > max_text_bytes) return error.InvalidHeuristicText;
    if (!std.unicode.utf8ValidateSlice(text)) return error.InvalidHeuristicText;
    for (text) |b| if (b < 32 or b == 127) return error.InvalidHeuristicText;
    if (looksSensitive(text)) return error.SensitiveHeuristic;
    return text;
}

fn containsIgnoreCase(haystack: Text, needle: Text) bool {
    if (needle.len == 0 or haystack.len < needle.len) return false;
    var i: usize = 0;
    while (i + needle.len <= haystack.len) : (i += 1) {
        if (std.ascii.eqlIgnoreCase(haystack[i .. i + needle.len], needle)) return true;
    }
    return false;
}

fn looksSensitive(text: Text) bool {
    for ([_]Text{
        "-----begin ",
        "bearer ",
        "sk-ant-",
        "sk-proj-",
        "sk-or-",
        "sk_live_",
        "sk_test_",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "aws_secret_access_key",
        "aiza",
    }) |marker| {
        if (containsIgnoreCase(text, marker)) return true;
    }
    // Generic sk-<16+ token chars> or AKIA<16 uppercase/digits>.
    var i: usize = 0;
    while (i + 19 <= text.len) : (i += 1) {
        if (eql(u8, text[i .. i + 3], "sk-")) {
            var k: usize = i + 3;
            while (k < text.len and (std.ascii.isAlphanumeric(text[k]) or text[k] == '_' or text[k] == '-')) : (k += 1) {}
            if (k - (i + 3) >= 16) return true;
        }
        if (i + 20 <= text.len and eql(u8, text[i .. i + 4], "AKIA")) {
            var ok = true;
            for (text[i + 4 .. i + 20]) |c| if (!std.ascii.isUpper(c) and !std.ascii.isDigit(c)) {
                ok = false;
                break;
            };
            if (ok) return true;
        }
    }
    return false;
}

/// Pure atomic delta application shared by every Store backend.
pub fn applyOps(a: A, doc: Document, ops: []const Op, timestamp: u64) !Document {
    if (doc.version != format_version or doc.entries.len > max_entries) return error.CorruptHeuristics;
    if (ops.len == 0 or ops.len > max_ops) return error.InvalidHeuristicOp;
    var items: std.ArrayList(Entry) = .empty;
    try items.ensureTotalCapacity(a, @min(max_entries, doc.entries.len + ops.len));
    var next_id = @max(doc.next_id, 1);
    for (doc.entries) |entry| {
        try validateId(entry.id);
        const id_num = std.fmt.parseInt(u64, entry.id[1..], 10) catch return error.CorruptHeuristics;
        if (id_num >= next_id) next_id = try std.math.add(u64, id_num, 1);
        try items.append(a, .{
            .id = try a.dupe(u8, entry.id),
            .text = try a.dupe(u8, entry.text),
            .updated = entry.updated,
        });
    }
    for (ops) |op| switch (op) {
        .add => |raw| {
            const text = try validateText(raw);
            for (items.items) |*existing| {
                if (eql(u8, existing.text, text)) {
                    existing.updated = timestamp;
                    break;
                }
            } else {
                if (items.items.len >= max_entries) return error.HeuristicsFull;
                const id = try std.fmt.allocPrint(a, "h{d}", .{next_id});
                next_id = try std.math.add(u64, next_id, 1);
                try items.append(a, .{ .id = id, .text = try a.dupe(u8, text), .updated = timestamp });
            }
        },
        .edit => |change| {
            try validateId(change.id);
            const text = try validateText(change.text);
            var target: ?usize = null;
            for (items.items, 0..) |existing, idx| {
                if (eql(u8, existing.id, change.id)) target = idx else if (eql(u8, existing.text, text)) return error.DuplicateHeuristic;
            }
            const index = target orelse return error.HeuristicNotFound;
            items.items[index].text = try a.dupe(u8, text);
            items.items[index].updated = timestamp;
        },
        .drop => |id| {
            try validateId(id);
            var target: ?usize = null;
            for (items.items, 0..) |existing, idx| {
                if (eql(u8, existing.id, id)) {
                    target = idx;
                    break;
                }
            }
            const index = target orelse return error.HeuristicNotFound;
            _ = items.orderedRemove(index);
        },
    };
    return .{ .version = format_version, .next_id = next_id, .entries = items.items };
}

pub fn decodeDocument(a: A, bytes: Text) !Document {
    try wire.checkJsonBounds(a, bytes, max_file_bytes, 4096);
    const parsed = std.json.parseFromSliceLeaky(Document, a, bytes, .{ .allocate = .alloc_always }) catch return error.CorruptHeuristics;
    if (parsed.version != format_version or parsed.entries.len > max_entries or parsed.next_id == 0) return error.CorruptHeuristics;
    for (parsed.entries, 0..) |entry, i| {
        validateId(entry.id) catch return error.CorruptHeuristics;
        _ = validateText(entry.text) catch return error.CorruptHeuristics;
        for (parsed.entries[0..i]) |prior| {
            if (eql(u8, prior.id, entry.id)) return error.CorruptHeuristics;
        }
    }
    return parsed;
}

pub fn encodeDocument(a: A, doc: Document) ![]u8 {
    const bytes = try std.json.Stringify.valueAlloc(a, doc, .{});
    if (bytes.len > max_file_bytes) return error.HeuristicsTooLarge;
    return bytes;
}

/// Renders an isolated read-only heuristics section appended to base instructions
/// when creating a new Thread, preserving Prompt Cache across turns.
pub fn renderInstructions(a: A, base: Text, doc: Document) !Text {
    var out: std.ArrayList(u8) = .empty;
    try out.appendSlice(a, base);
    try out.appendSlice(a, "\n\n## Workspace heuristics (empirical reference; verify against code and user instructions; use tools.heuristics.update for durable cross-task gotchas)\n");
    if (doc.entries.len == 0) {
        try out.appendSlice(a, "None recorded yet. Record only durable workspace gotchas learned after surprising failures or user corrections.\n");
        return out.items;
    }
    for (doc.entries) |entry| {
        try out.appendSlice(a, "- [");
        try out.appendSlice(a, entry.id);
        try out.appendSlice(a, "] ");
        try out.appendSlice(a, entry.text);
        try out.append(a, '\n');
    }
    return out.items;
}

pub fn definitions(a: A) ![]tools.ToolDefinition {
    const defs = try a.alloc(tools.ToolDefinition, 2);
    const list_in =
        \\{"type":"object","properties":{},"additionalProperties":false}
    ;
    const update_in =
        \\{"type":"object","properties":{"ops":{"type":"array","minItems":1,"maxItems":5,"items":{"type":"object","properties":{"op":{"type":"string","enum":["add","edit","drop"]},"id":{"type":"string"},"text":{"type":"string"}},"required":["op"],"additionalProperties":false}}},"required":["ops"],"additionalProperties":false}
    ;
    const result_out =
        \\{"type":"object","properties":{"entries":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"text":{"type":"string"},"updated":{"type":"integer"}},"required":["id","text","updated"]}},"capacity":{"type":"integer"},"remaining":{"type":"integer"}},"required":["entries","capacity","remaining"]}
    ;
    defs[0] = .{
        .name = list_tool,
        .description = "List active workspace heuristics and remaining capacity.",
        .execution_mode = .parallel,
        .replay = .safe,
        .input_schema = try std.json.parseFromSliceLeaky(V, a, list_in, .{}),
        .output_schema = try std.json.parseFromSliceLeaky(V, a, result_out, .{}),
    };
    defs[1] = .{
        .name = update_tool,
        .description = "Apply 1 to 5 atomic delta operations (add, edit, drop) to workspace heuristics. Record only durable, cross-task gotchas (never secrets or one-off task notes).",
        .execution_mode = .sequential,
        .replay = .unsafe,
        .input_schema = try std.json.parseFromSliceLeaky(V, a, update_in, .{}),
        .output_schema = try std.json.parseFromSliceLeaky(V, a, result_out, .{}),
    };
    return defs;
}

fn parseOps(a: A, arguments: V) ![]const Op {
    if (arguments != .object) return error.InvalidHeuristicOp;
    const raw = arguments.object.get("ops") orelse return error.InvalidHeuristicOp;
    if (raw != .array or raw.array.items.len == 0 or raw.array.items.len > max_ops) return error.InvalidHeuristicOp;
    const ops = try a.alloc(Op, raw.array.items.len);
    for (raw.array.items, ops) |item, *dst| {
        if (item != .object) return error.InvalidHeuristicOp;
        const kind_v = item.object.get("op") orelse return error.InvalidHeuristicOp;
        if (kind_v != .string) return error.InvalidHeuristicOp;
        const kind = kind_v.string;
        if (eql(u8, kind, "add")) {
            if (item.object.contains("id")) return error.InvalidHeuristicOp;
            const text_v = item.object.get("text") orelse return error.InvalidHeuristicOp;
            if (text_v != .string) return error.InvalidHeuristicOp;
            dst.* = .{ .add = text_v.string };
        } else if (eql(u8, kind, "edit")) {
            const id_v = item.object.get("id") orelse return error.InvalidHeuristicOp;
            const text_v = item.object.get("text") orelse return error.InvalidHeuristicOp;
            if (id_v != .string or text_v != .string) return error.InvalidHeuristicOp;
            dst.* = .{ .edit = .{ .id = id_v.string, .text = text_v.string } };
        } else if (eql(u8, kind, "drop")) {
            if (item.object.contains("text")) return error.InvalidHeuristicOp;
            const id_v = item.object.get("id") orelse return error.InvalidHeuristicOp;
            if (id_v != .string) return error.InvalidHeuristicOp;
            dst.* = .{ .drop = id_v.string };
        } else return error.InvalidHeuristicOp;
    }
    return ops;
}

fn structuredDoc(a: A, doc: Document) !V {
    const payload = try std.json.Stringify.valueAlloc(a, .{
        .entries = doc.entries,
        .capacity = max_entries,
        .remaining = max_entries -| doc.entries.len,
    }, .{});
    return std.json.parseFromSliceLeaky(V, a, payload, .{ .allocate = .alloc_always });
}

fn failResult(a: A, invoke: tools.Invocation, timestamp: u64, code: Text, message: Text) !tools.ToolResult {
    return .{
        .ticket = invoke.ticket,
        .timestamp = timestamp,
        .status = .failed,
        .output = &.{},
        .diagnostics = try a.dupe(msg.Diagnostic, &.{.{ .severity = .@"error", .code = code, .message = message }}),
    };
}

pub fn call(store: Store, io: Io, a: A, invoke: tools.Invocation, timestamp: u64) !tools.ToolResult {
    if (eql(u8, invoke.name, list_tool)) {
        if (invoke.arguments != .object or invoke.arguments.object.count() != 0)
            return failResult(a, invoke, timestamp, "invalid_arguments", "heuristics.list takes no arguments.");
        const doc = store.load(io, a) catch |err| switch (err) {
            error.OutOfMemory, error.Canceled => return err,
            else => return failResult(a, invoke, timestamp, "storage_error", "Could not read workspace heuristics."),
        };
        const value = try structuredDoc(a, doc);
        const summary = try std.fmt.allocPrint(a, "{d}/{d} workspace heuristics.", .{ doc.entries.len, max_entries });
        return .{
            .ticket = invoke.ticket,
            .timestamp = timestamp,
            .status = .completed,
            .output = try a.dupe(msg.Content, &.{.{ .text = .{ .text = summary } }}),
            .structured_output = value,
        };
    }
    if (eql(u8, invoke.name, update_tool)) {
        const ops = parseOps(a, invoke.arguments) catch
            return failResult(a, invoke, timestamp, "invalid_arguments", "Provide 1 to 5 valid add, edit or drop operations.");
        const doc = store.apply(io, a, ops, timestamp) catch |err| switch (err) {
            error.OutOfMemory, error.Canceled => return err,
            error.HeuristicsFull => return failResult(a, invoke, timestamp, "heuristics_full", "Workspace heuristics limit reached (32). Edit or drop an existing item first."),
            error.HeuristicNotFound => return failResult(a, invoke, timestamp, "not_found", "Referenced heuristic ID does not exist."),
            error.DuplicateHeuristic => return failResult(a, invoke, timestamp, "duplicate", "Another heuristic already has identical text."),
            error.SensitiveHeuristic => return failResult(a, invoke, timestamp, "sensitive_data", "Refused to store text matching a credential or secret pattern."),
            error.InvalidHeuristicText, error.InvalidHeuristicId, error.InvalidHeuristicOp => return failResult(a, invoke, timestamp, "invalid_arguments", "Heuristic text must be single-line UTF-8 within 240 bytes."),
            else => return failResult(a, invoke, timestamp, "storage_error", "Could not persist workspace heuristics."),
        };
        const value = try structuredDoc(a, doc);
        const summary = try std.fmt.allocPrint(a, "Updated workspace heuristics ({d}/{d}).", .{ doc.entries.len, max_entries });
        return .{
            .ticket = invoke.ticket,
            .timestamp = timestamp,
            .status = .completed,
            .output = try a.dupe(msg.Content, &.{.{ .text = .{ .text = summary } }}),
            .structured_output = value,
        };
    }
    return error.UnknownTool;
}

/// In-memory Store backend suitable for tests, embedded hosts and WASI.
pub const MemoryStore = struct {
    gpa: A,
    arena: std.heap.ArenaAllocator,
    doc: Document = .{},

    pub fn init(gpa: A) MemoryStore {
        return .{ .gpa = gpa, .arena = .init(gpa) };
    }

    pub fn deinit(self: *MemoryStore) void {
        self.arena.deinit();
    }

    pub fn interface(self: *MemoryStore) Store {
        return .{
            .context = self,
            .load_fn = loadImpl,
            .apply_fn = applyImpl,
            .clear_fn = clearImpl,
        };
    }

    fn copyDoc(a: A, doc: Document) !Document {
        const entries = try a.alloc(Entry, doc.entries.len);
        for (doc.entries, entries) |src, *dst| {
            dst.* = .{ .id = try a.dupe(u8, src.id), .text = try a.dupe(u8, src.text), .updated = src.updated };
        }
        return .{ .version = doc.version, .next_id = doc.next_id, .entries = entries };
    }

    fn loadImpl(ctx: *anyopaque, _: Io, a: A) !Document {
        const self: *MemoryStore = @ptrCast(@alignCast(ctx));
        return copyDoc(a, self.doc);
    }

    fn applyImpl(ctx: *anyopaque, _: Io, a: A, ops: []const Op, timestamp: u64) !Document {
        const self: *MemoryStore = @ptrCast(@alignCast(ctx));
        var next_arena: std.heap.ArenaAllocator = .init(self.gpa);
        errdefer next_arena.deinit();
        const next_doc = try applyOps(next_arena.allocator(), self.doc, ops, timestamp);
        const result = try copyDoc(a, next_doc);
        self.arena.deinit();
        self.arena = next_arena;
        self.doc = next_doc;
        return result;
    }

    fn clearImpl(ctx: *anyopaque, _: Io) !void {
        const self: *MemoryStore = @ptrCast(@alignCast(ctx));
        _ = self.arena.reset(.free_all);
        self.doc = .{};
    }
};

/// Default native zero-dependency backend: one 0600 atomic JSON file per workspace
/// under ~/.octoii/heuristics/<hash>.json, guarded by a per-workspace lock file.
pub const FileStore = struct {
    user_dir: Io.Dir,
    key: [32]u8,

    pub fn init(user_dir: Io.Dir, workspace: Text) FileStore {
        return .{ .user_dir = user_dir, .key = workspaceKey(workspace) };
    }

    pub fn interface(self: *FileStore) Store {
        return .{
            .context = self,
            .load_fn = loadImpl,
            .apply_fn = applyImpl,
            .clear_fn = clearImpl,
        };
    }

    fn dataName(self: *const FileStore, buf: *[37]u8) Text {
        @memcpy(buf[0..32], &self.key);
        @memcpy(buf[32..37], ".json");
        return buf[0..37];
    }

    fn lockName(self: *const FileStore, buf: *[37]u8) Text {
        @memcpy(buf[0..32], &self.key);
        @memcpy(buf[32..37], ".lock");
        return buf[0..37];
    }

    fn lock(self: *const FileStore, dir: Io.Dir, io: Io) !Io.File {
        var name_buf: [37]u8 = undefined;
        const name = self.lockName(&name_buf);
        return dir.createFile(io, name, .{ .exclusive = true, .lock = .exclusive, .permissions = .fromMode(0o600) }) catch |err| switch (err) {
            error.PathAlreadyExists => try dir.openFile(io, name, .{ .mode = .read_write, .lock = .exclusive, .follow_symlinks = false }),
            else => return err,
        };
    }

    fn readIn(self: *const FileStore, dir: Io.Dir, io: Io, a: A) !Document {
        var name_buf: [37]u8 = undefined;
        const f = dir.openFile(io, self.dataName(&name_buf), .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return .{},
            else => return err,
        };
        defer f.close(io);
        const stat = try f.stat(io);
        if (stat.kind != .file or stat.size > max_file_bytes) return error.CorruptHeuristics;
        if (builtin.os.tag != .windows and builtin.os.tag != .wasi and (stat.permissions.toMode() & 0o077) != 0)
            return error.InsecureHeuristicsFile;
        const buf = try a.alloc(u8, @intCast(stat.size));
        if (try f.readPositionalAll(io, buf, 0) != buf.len) return error.ReadFailed;
        return decodeDocument(a, buf);
    }

    fn loadImpl(ctx: *anyopaque, io: Io, a: A) !Document {
        const self: *FileStore = @ptrCast(@alignCast(ctx));
        const dir = self.user_dir.openDir(io, namespace, .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return .{},
            else => return err,
        };
        defer dir.close(io);
        return self.readIn(dir, io, a);
    }

    fn syncDir(dir: Io.Dir, io: Io) !void {
        if (builtin.os.tag == .wasi or builtin.os.tag == .windows) return;
        const opened = try dir.openDir(io, ".", .{ .iterate = true });
        defer opened.close(io);
        const f: Io.File = .{ .handle = opened.handle, .flags = .{ .nonblocking = false } };
        try f.sync(io);
    }

    fn applyImpl(ctx: *anyopaque, io: Io, a: A, ops: []const Op, timestamp: u64) !Document {
        const self: *FileStore = @ptrCast(@alignCast(ctx));
        const dir = try self.user_dir.createDirPathOpen(io, namespace, .{ .permissions = .fromMode(0o700), .open_options = .{ .follow_symlinks = false } });
        defer dir.close(io);
        const held = try self.lock(dir, io);
        defer held.close(io);
        const current = try self.readIn(dir, io, a);
        const updated = try applyOps(a, current, ops, timestamp);
        const bytes = try encodeDocument(a, updated);
        var name_buf: [37]u8 = undefined;
        var tmp = try dir.createFileAtomic(io, self.dataName(&name_buf), .{ .permissions = .fromMode(0o600), .replace = true });
        defer tmp.deinit(io);
        try tmp.file.writePositionalAll(io, bytes, 0);
        try tmp.file.sync(io);
        try tmp.replace(io);
        try syncDir(dir, io);
        return updated;
    }

    fn clearImpl(ctx: *anyopaque, io: Io) !void {
        const self: *FileStore = @ptrCast(@alignCast(ctx));
        const dir = self.user_dir.openDir(io, namespace, .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound => return,
            else => return err,
        };
        defer dir.close(io);
        const held = try self.lock(dir, io);
        defer held.close(io);
        var name_buf: [37]u8 = undefined;
        dir.deleteFile(io, self.dataName(&name_buf)) catch |err| switch (err) {
            error.FileNotFound => {},
            else => return err,
        };
        try syncDir(dir, io);
    }
};

test "heuristics delta ops enforce atomicity, bounds, deduplication and secret filtering" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var mem = MemoryStore.init(t.allocator);
    defer mem.deinit();
    const store = mem.interface();
    const defs = try definitions(a);
    try t.expectEqual(2, defs.len);
    try t.expectEqual(.parallel, defs[0].execution_mode);
    try t.expectEqual(.sequential, defs[1].execution_mode);

    // Add, dedupe, edit, drop via tool dispatcher.
    const add_args = try std.json.parseFromSliceLeaky(V, a,
        \\{"ops":[{"op":"add","text":"Run zig fmt --check before committing"},{"op":"add","text":"Run zig fmt --check before committing"}]}
    , .{});
    const first = try call(store, t.io, a, .{ .ticket = .{ .id = @fromBackingInt(1) }, .name = update_tool, .arguments = add_args }, 100);
    try t.expectEqual(.completed, first.status);
    try t.expectEqual(1, first.structured_output.?.object.get("entries").?.array.items.len);

    // Atomic rejection on missing ID leaves existing state untouched.
    const bad_batch = try std.json.parseFromSliceLeaky(V, a,
        \\{"ops":[{"op":"add","text":"Should roll back"},{"op":"drop","id":"h999"}]}
    , .{});
    const failed = try call(store, t.io, a, .{ .ticket = .{ .id = @fromBackingInt(2) }, .name = update_tool, .arguments = bad_batch }, 101);
    try t.expectEqual(.failed, failed.status);
    try t.expectEqualStrings("not_found", failed.diagnostics[0].code.?);
    try t.expectEqual(1, (try store.load(t.io, a)).entries.len);

    // Reject credential-like text and multi-line text.
    const secret_args = try std.json.parseFromSliceLeaky(V, a,
        \\{"ops":[{"op":"add","text":"Use Bearer synthetic-secret-token-123456"}]}
    , .{});
    const secret_fail = try call(store, t.io, a, .{ .ticket = .{ .id = @fromBackingInt(3) }, .name = update_tool, .arguments = secret_args }, 102);
    try t.expectEqual(.failed, secret_fail.status);
    try t.expectEqualStrings("sensitive_data", secret_fail.diagnostics[0].code.?);

    // Edit and render instructions.
    const edit_args = try std.json.parseFromSliceLeaky(V, a,
        \\{"ops":[{"op":"edit","id":"h1","text":"Run zig fmt --check build.zig src first"}]}
    , .{});
    const edited = try call(store, t.io, a, .{ .ticket = .{ .id = @fromBackingInt(4) }, .name = update_tool, .arguments = edit_args }, 103);
    try t.expectEqual(.completed, edited.status);
    const rendered = try renderInstructions(a, "Base", try store.load(t.io, a));
    try t.expect(std.mem.find(u8, rendered, "- [h1] Run zig fmt --check build.zig src first") != null);

    // Fill to max_entries (32) and verify 33rd add is rejected cleanly.
    var count: usize = 1;
    while (count < max_entries) : (count += 1) {
        const text = try std.fmt.allocPrint(a, "Rule number {d}", .{count});
        _ = try store.apply(t.io, a, &.{.{ .add = text }}, 200 + count);
    }
    try t.expectError(error.HeuristicsFull, store.apply(t.io, a, &.{.{ .add = "One too many" }}, 300));
    try store.clear(t.io);
    try t.expectEqual(0, (try store.load(t.io, a)).entries.len);
}

test "file store isolates workspaces and persists atomically" {
    if (builtin.os.tag == .wasi or builtin.os.tag == .windows) return error.SkipZigTest;
    const t = std.testing;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();

    var alpha = FileStore.init(tmp.dir, "/repo/alpha");
    var beta = FileStore.init(tmp.dir, "/repo/beta");
    const sa = alpha.interface();
    const sb = beta.interface();
    try t.expectEqual(0, (try sa.load(t.io, a)).entries.len);
    _ = try sa.apply(t.io, a, &.{.{ .add = "Use -j2 under WASI" }}, 10);
    try t.expectEqual(1, (try sa.load(t.io, a)).entries.len);
    try t.expectEqual(0, (try sb.load(t.io, a)).entries.len);
    try sa.clear(t.io);
    try t.expectEqual(0, (try sa.load(t.io, a)).entries.len);
}

test "fuzz bounded heuristic document decoder" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            if (decodeDocument(arena.allocator(), buf[0..n])) |doc| {
                try std.testing.expect(doc.entries.len <= max_entries);
            } else |_| {}
        }
    }.check, .{});
}
