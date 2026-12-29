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

fn writeControl(out: *json.Stringify, control: s.Control) !void {
    try out.objectField("control");
    try out.beginObject();
    try wire.writeFields(out, control);
    try out.endObject();
}

fn writeSteering(out: *json.Stringify, items: []const s.Entry) !void {
    try out.objectField("steering");
    try out.beginArray();
    for (items) |item| try item.write(out);
    try out.endArray();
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
    try out.beginObject();
    try decimal(&out, "revision", state.config.revision);
    if (state.config.model) |ref| {
        try out.objectField("model");
        try out.write(ref);
    }
    inline for (.{ "reasoning", "reserve_tokens", "keep_recent_tokens", "disabled_tools" }) |key| {
        if (@field(state.config, key)) |value| {
            try out.objectField(comptime wire.key(key));
            try out.write(value);
        }
    }
    try out.endObject();
    try out.objectField("usage");
    try out.beginObject();
    try wire.writeFields(&out, state.usage);
    try out.endObject();
    try out.objectField("compaction");
    try out.write(state.compaction);
    try out.objectField("codeStore");
    if (state.code_store) |ref| {
        try out.beginObject();
        try out.objectField("blob");
        try out.write(&std.fmt.bytesToHex(ref.digest, .lower));
        try decimal(&out, "size", ref.size);
        try out.endObject();
    } else try out.write(null);
    try out.objectField("execution");
    if (state.summary != null or state.preparation != null) {
        if (state.execution != null) return error.InvalidExecution;
        try out.beginObject();
        if (state.preparation) |prep| {
            try out.objectField("turn");
            try out.write(prep.turn);
            try writeSteering(&out, prep.steering);
            try writeControl(&out, state.control);
        }
        try out.objectField("summary");
        if (state.summary) |job| {
            try out.beginObject();
            try decimal(&out, "configRevision", job.config_revision);
            try out.objectField("start");
            try out.write(job.start);
            try out.objectField("end");
            try out.write(job.end);
            try out.objectField("previous");
            try out.write(job.previous);
            try out.objectField("firstId");
            try out.write(job.first_id);
            try out.objectField("reason");
            try out.write(job.reason);
            try out.objectField("before");
            try out.write(job.before);
            try out.objectField("retryAt");
            try out.write(job.retry_at);
            try out.objectField("retryPolicy");
            try out.beginObject();
            try wire.writeFields(&out, job.retry_policy);
            try out.endObject();
            try out.objectField("invalidated");
            try out.write(job.invalidated);
            try out.objectField("from");
            try out.write(job.from);
            try out.objectField("count");
            try out.write(job.count);
            try out.objectField("ticket");
            try out.write(job.ticket);
            try out.objectField("model");
            try out.write(job.binding.ref);
            try out.objectField("source");
            try out.write(job.binding.source);
            try out.objectField("contextWindow");
            try out.write(job.binding.context_window);
            if (job.binding.max_output_tokens) |maximum| {
                try out.objectField("maxOutputTokens");
                try out.write(maximum);
            }
            try out.objectField("images");
            try out.write(job.binding.images);
            try out.objectField("options");
            try out.beginObject();
            try wire.writeFields(&out, job.binding.options);
            try out.endObject();
            try out.endObject();
        } else try out.write(null);
        try out.endObject();
    } else if (state.execution) |e| {
        try out.beginObject();
        try out.objectField("turn");
        try out.write(e.turn);
        try decimal(&out, "configRevision", e.config_revision);
        if (e.preview_bytes) |cap| {
            try out.objectField("previewBytes");
            try out.write(cap);
        }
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
        if (e.reads) |reads| {
            if (e.tool != null or reads.slots.len == 0 or reads.slots.len > 32) return error.InvalidExecution;
            try out.objectField("reads");
            try out.beginObject();
            try wire.writeFields(&out, reads);
            try out.endObject();
        }
        try writeSteering(&out, e.steering);
        try writeControl(&out, state.control);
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

fn location(v: Json) !s.Location {
    try object(v, 2);
    const loc: s.Location = .{ .segment = try integer(u32, v, "segment"), .offset = try number(v, "offset") };
    if (loc.segment == 0 or loc.offset > max_segment) return error.Corrupt;
    return loc;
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
    } else if (std.mem.eql(u8, name, "compaction")) {
        try object(v, 5);
        const text = try str(v, "summary");
        if (turn != null or text.len > 256 * 1024 or std.mem.trim(u8, text, " \r\n\t").len == 0) return error.Corrupt;
        entry.data = .{ .compaction = .{ .summary = text, .from = try location(try field(v, "from")) } };
    } else if (std.mem.eql(u8, name, "usage")) {
        try object(v, if (turn == null) 9 else 10);
        const purpose = try str(v, "purpose");
        const status = try str(v, "status");
        const summary = std.mem.eql(u8, purpose, "summary");
        const outcome = std.meta.stringToEnum(s.AttemptStatus, status) orelse return error.Corrupt;
        if (!summary and (turn == null or !std.mem.eql(u8, purpose, "conversation") or outcome == .completed)) return error.Corrupt;
        entry.data = .{ .usage = .{
            .summary = summary,
            .status = outcome,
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

fn readSteering(arena: Allocator, active: Json) ![]const s.Entry {
    const pending = try field(active, "steering");
    if (pending != .array or pending.array.items.len > 128) return error.Corrupt;
    const steering = try arena.alloc(s.Entry, pending.array.items.len);
    for (steering, pending.array.items) |*item, row| item.* = try parseEntry(arena, row);
    return steering;
}

pub fn decodeState(arena: Allocator, bytes: []const u8) !s.State {
    const v = try tree(arena, bytes, max_state, 1024 * 1024);
    try object(v, 10);
    if (try integer(u32, v, "version") != 1) return error.UnsupportedVersion;
    const pos = try field(v, "position");
    try object(pos, 3);
    const config = try field(v, "config");
    const revision = try number(config, "revision");
    const preferred = if (config.object.contains("model")) try model.ModelRef.parse(try str(config, "model")) else null;
    var prefs: s.ThreadConfig = .{ .revision = revision, .model = preferred };
    var count: usize = if (preferred == null) 1 else 2;
    inline for (.{ "reasoning", "reserve_tokens", "keep_recent_tokens", "disabled_tools" }) |key| {
        if (config.object.get(comptime wire.key(key))) |stored| {
            if (stored == .null) return error.Corrupt;
            @field(prefs, key) = try wire.read(@FieldType(s.ThreadConfig, key), arena, stored);
            count += 1;
        }
    }
    try object(config, count);
    try prefs.ownDisabled(arena);
    if ((revision == 0 and !prefs.empty()) or prefs.reserve_tokens == 0) return error.Corrupt;
    if (preferred) |ref| if (revision == 0 or ref.provider.len > 1024 or ref.id.len > 4096) return error.Corrupt;
    var state: s.State = .{
        .config = prefs,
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
    if (revision > state.position.revision or state.next_id == 0 or state.position.revision == 0 or state.position.segment == 0 or
        state.position.segment > max_rows or state.position.offset > max_segment) return error.Corrupt;
    const code_store = try field(v, "codeStore");
    if (code_store != .null) {
        try object(code_store, 2);
        var hash: [32]u8 = undefined;
        const hex = try str(code_store, "blob");
        if (hex.len != 64) return error.Corrupt;
        _ = std.fmt.hexToBytes(&hash, hex) catch return error.Corrupt;
        const size = try number(code_store, "size");
        if (size == 0 or size > 8 * 1024 * 1024) return error.Corrupt;
        state.code_store = .{ .digest = hash, .size = @intCast(size) };
    }
    const marker = try field(v, "compaction");
    if (marker != .null) {
        const loc = try location(marker);
        if (!loc.before(.{ .segment = state.position.segment, .offset = state.position.offset })) return error.Corrupt;
        state.compaction = loc;
    }
    const active = try field(v, "execution");
    if (active == .null) return state;
    if (active == .object and active.object.contains("summary")) {
        const preparing = active.object.contains("turn");
        try object(active, if (preparing) 4 else 1);
        if (preparing) state.control = try wire.read(s.Control, arena, try field(active, "control"));
        if (preparing) state.preparation = .{ .turn = try ids.EntryId.parse(try str(active, "turn")), .steering = try readSteering(arena, active) };
        const job = try field(active, "summary");
        if (job == .null) {
            if (!preparing) return error.Corrupt;
            return state;
        }
        if (job != .object) return error.Corrupt;
        const maximum = if (job.object.contains("maxOutputTokens")) try integer(u32, job, "maxOutputTokens") else null;
        try object(job, if (maximum == null) 18 else 19);
        if (maximum == 0) return error.Corrupt;
        const ticket = try field(job, "ticket");
        try object(ticket, 2);
        state.summary = .{
            .config_revision = try number(job, "configRevision"),
            .reason = try wire.read(s.Reason, arena, try field(job, "reason")),
            .before = try integer(u64, job, "before"),
            .retry_at = try wire.read(?u64, arena, try field(job, "retryAt")),
            .retry_policy = try wire.read(model.RetryPolicy, arena, try field(job, "retryPolicy")),
            .invalidated = try wire.read(bool, arena, try field(job, "invalidated")),
            .ticket = .{ .id = try ids.CallId.parse(try str(ticket, "id")), .attempt = try integer(u32, ticket, "attempt") },
            .binding = .{
                .ref = try model.ModelRef.parse(try str(job, "model")),
                .source = try wire.read(?[]const u8, arena, try field(job, "source")),
                .options = try wire.read(model.ModelOptions, arena, try field(job, "options")),
                .context_window = try wire.read(?u32, arena, try field(job, "contextWindow")),
                .max_output_tokens = maximum,
                .images = try wire.read(model.ImageInput, arena, try field(job, "images")),
            },
            .count = try integer(u32, job, "count"),
            .from = try location(try field(job, "from")),
            .start = try integer(u32, job, "start"),
            .end = try integer(u32, job, "end"),
            .previous = try wire.read(?[]const u8, arena, try field(job, "previous")),
            .first_id = try wire.read(?ids.CallId, arena, try field(job, "firstId")),
        };
        const chunk = state.summary.?;
        if (chunk.config_revision > revision or chunk.ticket.attempt == 0 or chunk.ticket.attempt - 1 > chunk.retry_policy.max_retries or
            (chunk.retry_at != null and chunk.ticket.attempt < 2)) return error.Corrupt;
        if (chunk.binding.context_window == 0 or chunk.binding.options.max_output_tokens == 0) return error.Corrupt;
        if (maximum) |cap| if ((chunk.binding.options.max_output_tokens orelse 0) > cap) return error.Corrupt;
        if (chunk.start >= chunk.end or chunk.end > chunk.count or (chunk.start == 0) != (chunk.previous == null) or (chunk.start != 0 and chunk.first_id == null)) return error.Corrupt;
        if (chunk.previous) |text| if (text.len > 256 * 1024 or std.mem.trim(u8, text, " \r\n\t").len == 0) return error.Corrupt;
        if (chunk.first_id) |first| if (@backingInt(first) >= @backingInt(chunk.ticket.id)) return error.Corrupt;
        return state;
    }
    if (active != .object) return error.Corrupt;
    const reads = active.object.get("reads");
    const cap = if (active.object.contains("previewBytes")) try integer(u32, active, "previewBytes") else null;
    try object(active, 14 + @as(usize, @intFromBool(reads != null)) + @as(usize, @intFromBool(cap != null)));
    if (cap) |n| if (n < 256 or n > 50 * 1024) return error.Corrupt;
    const config_revision = try number(active, "configRevision");
    if (config_revision > revision) return error.Corrupt;
    if (reads) |batch| {
        const slots = try field(batch, "slots");
        if (slots != .array or slots.array.items.len == 0 or slots.array.items.len > 32 or (try field(active, "tool")) != .null) return error.Corrupt;
    }
    state.control = try wire.read(s.Control, arena, try field(active, "control"));
    const ticket = try field(active, "ticket");
    try object(ticket, 2);
    const cancelling = try field(active, "cancelling");
    if (cancelling != .bool) return error.Corrupt;
    const steering = try readSteering(arena, active);
    state.execution = .{
        .config_revision = config_revision,
        .preview_bytes = cap,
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
        .reads = if (reads) |batch| try wire.read(@import("../tools.zig").Reads, arena, batch) else null,
        .steering = steering,
    };
    return state;
}
