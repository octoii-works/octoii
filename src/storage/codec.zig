//! Canonical writer and bounded, arena-owned reader for the current storage format.
const std = @import("std");
const Allocator = std.mem.Allocator;
const json = std.json;
const Json = json.Value;
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const wire = @import("../message/wire.zig");
const s = @import("../storage.zig");

pub const max_state = 6 * 1024 * 1024;
pub const max_segment = 8 * 1024 * 1024;
pub const max_history = 64 * 1024 * 1024;
pub const max_rows = 100_000;
pub const max_line = 1024 * 1024 + 8192;

fn decimal(out: *json.Stringify, name: []const u8, n: u64) !void {
    var buf: [20]u8 = undefined;
    try out.objectField(name);
    try out.write(std.fmt.bufPrint(&buf, "{d}", .{n}) catch unreachable);
}

pub fn historyBytes(arena: Allocator, entries: []const s.Entry) ![]const u8 {
    var buf = std.Io.Writer.Allocating.init(arena);
    defer buf.deinit();
    for (entries) |entry| {
        var out: json.Stringify = .{ .writer = &buf.writer };
        const start = buf.written().len;
        try entry.write(&out);
        try buf.writer.writeByte('\n');
        if (buf.written().len - start > max_line or buf.written().len > max_segment) return error.HistoryLimit;
    }
    return buf.toOwnedSlice();
}

pub fn stateBytes(arena: Allocator, state: s.State) ![]const u8 {
    var buf = std.Io.Writer.Allocating.init(arena);
    defer buf.deinit();
    var out: json.Stringify = .{ .writer = &buf.writer };
    try out.beginObject();
    try out.objectField("version");
    try out.write(@as(u32, 1));
    try out.objectField("id");
    try out.write(state.id);
    try out.objectField("position");
    try out.beginObject();
    try decimal(&out, "revision", state.position.revision);
    try out.objectField("segment");
    try out.write(state.position.segment);
    try decimal(&out, "offset", state.position.offset);
    try out.endObject();
    try decimal(&out, "nextId", state.next_id);
    try out.objectField("updatedAt");
    try out.write(state.updated_at);
    try out.objectField("config");
    try out.write(.{ .revision = "0" });
    try out.objectField("usage");
    try out.beginObject();
    try wire.writeFields(&out, state.usage);
    try out.endObject();
    inline for (.{ "compaction", "codeStore" }) |name| {
        try out.objectField(name);
        try out.write(null);
    }
    try out.objectField("execution");
    if (state.execution) |e| {
        try out.beginObject();
        try out.objectField("turn");
        try out.write(e.turn);
        try out.objectField("model");
        try out.write(e.model);
        try out.objectField("ticket");
        try out.write(e.ticket);
        try out.objectField("cutoff");
        try out.write(e.cutoff);
        try out.objectField("cancelling");
        try out.write(e.cancelling);
        try out.objectField("source");
        try out.write(e.source);
        try out.objectField("retryAt");
        try out.write(e.retry_at);
        try out.objectField("retryPolicy");
        try out.beginObject();
        try wire.writeFields(&out, e.retry_policy);
        try out.endObject();
        try out.objectField("options");
        try out.beginObject();
        try wire.writeFields(&out, e.options);
        try out.endObject();
        try out.objectField("binding");
        try out.write(e.binding);
        try out.objectField("tool");
        if (e.tool) |tool| {
            try out.beginObject();
            try wire.writeFields(&out, tool);
            try out.endObject();
        } else try out.write(null);
        try out.objectField("steering");
        try out.beginArray();
        for (e.steering) |item| try item.write(&out);
        try out.endArray();
        try out.endObject();
    } else try out.write(null);
    try out.endObject();
    if (buf.written().len > max_state) return error.StateLimit;
    return buf.toOwnedSlice();
}

fn object(value: Json, count: usize) !void {
    if (value != .object or value.object.count() != count) return error.Corrupt;
}

fn field(value: Json, name: []const u8) !Json {
    if (value != .object) return error.Corrupt;
    return value.object.get(name) orelse error.Corrupt;
}

fn str(value: Json, name: []const u8) ![]const u8 {
    const v = try field(value, name);
    if (v != .string) return error.Corrupt;
    return v.string;
}

fn integer(comptime T: type, value: Json, name: []const u8) !T {
    const v = try field(value, name);
    if (v != .number_string) return error.Corrupt;
    return std.fmt.parseInt(T, v.number_string, 10) catch error.Corrupt;
}

fn number(value: Json, name: []const u8) !u64 {
    const text = try str(value, name);
    if (std.mem.eql(u8, text, "0")) return 0;
    return @backingInt(try ids.EntryId.parse(text));
}

fn tree(arena: Allocator, bytes: []const u8, limit: usize, tokens: usize) !Json {
    try wire.checkJsonBounds(arena, bytes, limit, tokens);
    return json.parseFromSliceLeaky(Json, arena, bytes, .{ .parse_numbers = false, .allocate = .alloc_always });
}

fn parseEntry(arena: Allocator, v: Json) !s.Entry {
    const name = try str(v, "type");
    const id = try ids.EntryId.parse(try str(v, "id"));
    const timestamp = try integer(u64, v, "timestamp");
    const turn = if (v.object.contains("turn")) try ids.EntryId.parse(try str(v, "turn")) else null;
    var entry: s.Entry = .{ .id = id, .timestamp = timestamp, .turn = turn, .data = undefined };
    if (std.mem.eql(u8, name, "message")) {
        const m = try wire.tagged(msg.Message, arena, try field(v, "message"), "role");
        if ((m == .system) != (turn == null)) return error.Corrupt;
        if (v.object.contains("requestId")) {
            if (m != .user) return error.Corrupt;
            const key = try str(v, "requestId");
            if (key.len == 0 or key.len > 1024) return error.Corrupt;
            entry.request_id = key;
        }
        try object(v, 4 + @as(usize, @intFromBool(turn != null)) + @intFromBool(entry.request_id != null));
        _ = try wire.encodedSize(m);
        entry.data = .{ .message = m };
    } else if (std.mem.eql(u8, name, "turn_end")) {
        var end: s.TurnEnd = .{
            .turn = turn orelse return error.Corrupt,
            .status = std.meta.stringToEnum(s.TurnStatus, try str(v, "status")) orelse return error.Corrupt,
        };
        if (v.object.get("unprocessed")) |items| {
            if (items != .array or items.array.items.len > 128 or end.status == .completed) return error.Corrupt;
            const pending = try arena.alloc(ids.EntryId, items.array.items.len);
            for (pending, items.array.items) |*dest, item| {
                if (item != .string) return error.Corrupt;
                dest.* = try ids.EntryId.parse(item.string);
            }
            end.unprocessed = pending;
        }
        try object(v, if (v.object.contains("unprocessed")) 6 else 5);
        entry.data = .{ .turn_end = end };
    } else if (std.mem.eql(u8, name, "usage")) {
        try object(v, 10);
        if (turn == null or !std.mem.eql(u8, try str(v, "purpose"), "conversation") or
            !std.mem.eql(u8, try str(v, "status"), "failed")) return error.Corrupt;
        entry.data = .{ .usage = .{
            .ticket = .{ .id = try ids.CallId.parse(try str(v, "callId")), .attempt = try integer(u32, v, "attempt") },
            .model = try model.ModelRef.parse(try str(v, "model")),
            .usage = try wire.read(model.Usage, arena, try field(v, "usage")),
        } };
    } else return error.Corrupt;
    return entry;
}

pub fn decodeLine(arena: Allocator, line: []const u8) !s.Entry {
    return parseEntry(arena, try tree(arena, line, max_line, 16416));
}

pub fn decodeState(arena: Allocator, bytes: []const u8) !s.State {
    const v = try tree(arena, bytes, max_state, 1024 * 1024);
    try object(v, 10);
    if (try integer(u32, v, "version") != 1) return error.UnsupportedVersion;
    const pos = try field(v, "position");
    try object(pos, 3);
    const config = try field(v, "config");
    try object(config, 1);
    if (try number(config, "revision") != 0 or try field(v, "codeStore") != .null or
        try field(v, "compaction") != .null) return error.UnsupportedState;
    var state: s.State = .{
        .id = try ids.ThreadId.parse(try str(v, "id")),
        .position = .{
            .revision = try number(pos, "revision"),
            .segment = try integer(u32, pos, "segment"),
            .offset = try number(pos, "offset"),
        },
        .next_id = try number(v, "nextId"),
        .updated_at = try integer(u64, v, "updatedAt"),
        .usage = try wire.read(model.UsageTotals, arena, try field(v, "usage")),
        .execution = null,
    };
    if (state.next_id == 0 or state.position.revision == 0 or state.position.segment == 0 or
        state.position.segment > max_rows or state.position.offset > max_segment) return error.Corrupt;
    const active = try field(v, "execution");
    if (active == .null) return state;
    try object(active, 12);
    const ticket = try field(active, "ticket");
    try object(ticket, 2);
    const pending = try field(active, "steering");
    const cancelling = try field(active, "cancelling");
    if (cancelling != .bool or pending != .array or pending.array.items.len > 128) return error.Corrupt;
    const steering = try arena.alloc(s.Entry, pending.array.items.len);
    for (steering, pending.array.items) |*item, row| item.* = try parseEntry(arena, row);
    state.execution = .{
        .turn = try ids.EntryId.parse(try str(active, "turn")),
        .ticket = .{ .id = try ids.CallId.parse(try str(ticket, "id")), .attempt = try integer(u32, ticket, "attempt") },
        .cutoff = try ids.EntryId.parse(try str(active, "cutoff")),
        .model = try model.ModelRef.parse(try str(active, "model")),
        .cancelling = cancelling.bool,
        .source = try wire.read(?[]const u8, arena, try field(active, "source")),
        .retry_at = try wire.read(?u64, arena, try field(active, "retryAt")),
        .retry_policy = try wire.read(model.RetryPolicy, arena, try field(active, "retryPolicy")),
        .options = try wire.read(model.ModelOptions, arena, try field(active, "options")),
        .binding = try wire.read(?[]const u8, arena, try field(active, "binding")),
        .tool = try wire.read(?@import("../tools.zig").Frame, arena, try field(active, "tool")),
        .steering = steering,
    };
    return state;
}
