//! Canonical RFC-0001..0004 value types, persisted Event schema, JSONL Batch
//! encoding/decoding/integrity, and rebuildable JSON Checkpoint format.
const std = @import("std");
const ids = @import("ids.zig");
const image = @import("image.zig");
const model = @import("model.zig");
const search = @import("search.zig");
const codemode = @import("codemode.zig");
const context = @import("context.zig");
const Allocator = std.mem.Allocator;

pub const journal_version: u8 = 1;
pub const checkpoint_version: u8 = 1;
pub const segment_bytes: usize = 4 * 1024 * 1024;
pub const max_batch_bytes: usize = 8 * 1024 * 1024;
pub const max_checkpoint_bytes: usize = 8 * 1024 * 1024;
pub const overflow_bytes: usize = 16 * 1024;

pub const ThreadId = ids.ThreadId;
pub const InputId = ids.InputId;
pub const TurnId = ids.TurnId;
pub const OperationId = ids.OperationId;
pub const Ticket = ids.Ticket;
pub const FileVersion = ids.FileVersion;
pub const WriteCondition = ids.WriteCondition;
pub const Digest = ids.Digest;
pub const HexDigest = ids.HexDigest;
pub const DecimalU64 = ids.DecimalU64;

pub const Input = struct {
    id: InputId,
    text: []const u8,
    pipe_offset: ?u32 = null,
};

pub const Read = struct {
    path: []const u8,
    offset: u32 = 1,
    limit: u32 = 2000,
};

pub const Grep = search.Grep;
pub const Glob = search.Glob;

pub const Shell = struct {
    command: []const u8,
    timeoutMs: u32 = 120000,

    pub fn validate(self: Shell) !void {
        if (self.command.len == 0 or self.command.len > 64 * 1024 or
            std.mem.findScalar(u8, self.command, 0) != null or
            self.timeoutMs == 0 or self.timeoutMs > 600000) return error.InvalidCommand;
    }
};

/// RFC-0003 conditional write. `missing` creates a new file, `any` overwrites
/// unconditionally, `version` requires an exact 16-byte FileVersion match.
pub const Write = struct {
    path: []const u8,
    condition: WriteCondition = .missing,
    version: ?FileVersion = null,
    content: []const u8,

    pub fn validate(self: Write) !void {
        if (self.path.len == 0 or std.mem.findScalar(u8, self.path, 0) != null) return error.InvalidPath;
        switch (self.condition) {
            .version => if (self.version == null) return error.InvalidVersion,
            .missing, .any => if (self.version != null) return error.InvalidVersion,
        }
    }
};

/// RFC-0003 conditional edit requiring exact 16-byte FileVersion baseline.
pub const Edit = struct {
    path: []const u8,
    version: FileVersion,
    old: []const u8,
    new: []const u8,

    pub fn validate(self: Edit) !void {
        if (self.path.len == 0 or std.mem.findScalar(u8, self.path, 0) != null) return error.InvalidPath;
    }
};

pub const Action = union(enum) {
    read: Read,
    write: Write,
    edit: Edit,
    grep: Grep,
    glob: Glob,
    shell: Shell,
    execute: struct { code: []const u8 },
    external: struct {
        name: []const u8,
        arguments: []const u8,
        version: u32 = 1,
        read_only: bool = false,
        parallel: bool = false,
    },
    /// Schema-invalid call kept for paired model projection; never dispatched.
    invalid: struct { name: []const u8, arguments: []const u8, reason: []const u8 },

    pub fn parallelSafe(self: Action) bool {
        return switch (self) {
            .read => |r| !isInternalUri(r.path),
            .grep, .glob => true,
            .external => |e| e.parallel and e.read_only,
            else => false,
        };
    }

    pub fn mayMutate(self: Action) bool {
        return switch (self) {
            .read, .glob, .grep => false,
            .write, .edit, .shell => true,
            .external => |e| !e.read_only,
            .execute, .invalid => false,
        };
    }

    pub fn isReplayableRead(self: Action) bool {
        return switch (self) {
            .read, .glob, .grep => true,
            .external => |e| e.read_only,
            else => false,
        };
    }
};

pub fn isInternalUri(path: []const u8) bool {
    return std.mem.startsWith(u8, path, "history://") or std.mem.startsWith(u8, path, "blob://");
}

pub const ToolSet = struct {
    read: bool = true,
    write: bool = true,
    edit: bool = true,
    grep: bool = true,
    glob: bool = true,
    shell: bool = false,
    execute: bool = true,

    pub const none: ToolSet = .{
        .read = false,
        .write = false,
        .edit = false,
        .grep = false,
        .glob = false,
        .shell = false,
        .execute = false,
    };

    pub fn intersect(a: ToolSet, b: ToolSet) ToolSet {
        return .{
            .read = a.read and b.read,
            .write = a.write and b.write,
            .edit = a.edit and b.edit,
            .grep = a.grep and b.grep,
            .glob = a.glob and b.glob,
            .shell = a.shell and b.shell,
            .execute = a.execute and b.execute,
        };
    }

    pub fn contains(self: ToolSet, action: Action) bool {
        return switch (action) {
            .read => self.read,
            .write => self.write,
            .edit => self.edit,
            .glob => self.glob,
            .grep => self.grep,
            .shell => self.shell,
            .execute => self.execute,
            .invalid => false,
            .external => |ext| self.execute and (self.read or !std.mem.eql(u8, ext.name, "history.search")),
        };
    }

    pub fn any(self: ToolSet) bool {
        return self.read or self.write or self.edit or self.grep or self.glob or self.shell or self.execute;
    }
};

pub const HookScope = enum {
    none,
    mutations,
    all,

    pub fn matches(self: HookScope, action: Action) bool {
        return switch (self) {
            .none => false,
            .mutations => action.mayMutate(),
            .all => true,
        };
    }
};

pub const HookStage = enum { before, after };
pub const HookOutcome = enum { proceed, skip, failed };
pub const Outcome = enum { ok, failed, cancelled };
pub const Rejection = enum { disabled, skipped, hook_failed, script_failed, invalid_arguments };

pub const ImageRef = struct {
    format: image.Format,
    width: u32,
    height: u32,
    digest: HexDigest,

    pub fn init(img: model.Image, key: Digest) ImageRef {
        return .{ .format = img.format, .width = img.width, .height = img.height, .digest = .{ .bytes = key } };
    }

    pub fn fromImage(img: model.Image) !ImageRef {
        return init(img, try @import("blobs.zig").digest(img.data));
    }

    pub fn withBytes(self: ImageRef, bytes: []const u8) model.Image {
        return .{ .format = self.format, .width = self.width, .height = self.height, .data = bytes };
    }
};

pub const Result = struct {
    outcome: Outcome,
    rejection: ?Rejection = null,
    text: []const u8 = "",
    image: ?model.Image = null,
    image_ref: ?ImageRef = null,
    version: ?FileVersion = null,
    next_offset: ?usize = null,
    exit_code: ?u8 = null,
    output_path: ?[]const u8 = null,
    output_expired: ?bool = null,
    truncated: bool = false,

    pub fn detachImage(self: *Result, key: Digest) void {
        self.image_ref = ImageRef.init(self.image.?, key);
        self.image = null;
    }
};

pub const Message = union(enum) {
    user: Input,
    assistant: []const u8,
    call: struct { id: OperationId, action: Action, origin: ?model.Origin = null },
    result: struct { id: OperationId, value: Result, batch_end: bool },
    reply: model.Reply,
};

pub const Failure = enum {
    transport,
    rate_limit,
    temporary,
    authentication,
    quota,
    invalid,
    interrupted,
    overflow,
    cancelled,
};

pub const Status = enum { idle, running, waiting };
pub const Phase = enum { idle, model_request, hook, tool, after, parallel, uncertain, resolving_mutation, timer };

pub const Source = struct {
    thread: ThreadId,
    turn: TurnId,
    seq: DecimalU64 = .{ .value = 0 },
};

pub const Receipt = struct {
    input: Input,
    turn: TurnId,
    /// Journal Seq of input_accepted.
    seq: u64 = 0,
    /// One-based local history position. Zero means uninjected or unprocessed.
    position: usize = 0,
};

pub const Retry = struct {
    pub const max_retries = 2;
    pub const max_wait_ms = 10_000;
    count: u8 = 0,
    spent_ms: u64 = 0,
    due_ms: ?u64 = null,
    config_revision: u64 = 0,
    fingerprint: ?Digest = null,
    tools: ToolSet = .{},
};

pub const HistoryIds = @import("window.zig").Map;

pub const Location = struct { turn: TurnId, seq: DecimalU64 };

pub const CallRecord = struct {
    id: OperationId,
    action: Action,
    origin: ?model.Origin = null,
};

pub const ScriptPending = struct {
    id: u32,
    action: Action,
    name: []const u8,
    args: []const u8,
};

pub const ScriptSlotRecord = struct {
    result_seq: DecimalU64 = .{ .value = 0 },
    ticket: Ticket,
    action: Action,
    stage: enum { hook, tool, after, done },
    result: ?Result = null,
    pending: ?ScriptPending = null,
};

pub const ShellLogRecord = struct {
    id: [16]u8,
    digest: HexDigest,
    size: u64,
    message: usize,
    record_seq: u64 = 0,
    deadline: ?u64 = null,
    expired_seq: u64 = 0,
};

pub const ForkMessage = struct {
    message: Message,
    source: Source,
};

/// Durable Event payloads applied identically during live execution and recovery.
pub const EventData = union(enum) {
    input_accepted: struct {
        input: InputId,
        turn: TurnId,
        text: []const u8,
        pipe_offset: ?u32 = null,
        started_turn: bool,
    },
    request_prepared: struct {
        operation: OperationId,
        turn: TurnId,
        purpose: model.Purpose = .conversation,
        inputs: []const InputId = &.{},
        config_revision: u64 = 0,
        tools: ToolSet = .{},
        model: model.Model = .{},
    },
    model_attempt: struct {
        operation: OperationId,
        attempt: u32,
        purpose: model.Purpose = .conversation,
        chunk: ?usize = null,
        failure: ?Failure = null,
        usage: model.Usage = .{},
        retry_due_ms: ?u64 = null,
        retry_count: u8 = 0,
        spent_ms: u64 = 0,
    },
    model_response: struct {
        operation: OperationId,
        attempt: u32,
        text: []const u8 = "",
        calls: []const CallRecord = &.{},
        items: []const model.Item = &.{},
        refused: bool = false,
        usage: model.Usage = .{},
        usage_basis: ?DecimalU64 = null,
        context_tokens: ?u64 = null,
    },
    hook_requested: struct {
        shell_log: ?ShellLogRecord = null,
        operation: OperationId,
        attempt: u32,
        parent: ?OperationId = null,
        stage: HookStage,
        action: Action,
        actual: ?Result = null,
        slot_index: ?u16 = null,
    },
    hook_settled: struct {
        operation: OperationId,
        attempt: u32,
        parent: ?OperationId = null,
        outcome: HookOutcome,
        rewritten_action: ?Action = null,
        slot_index: ?u16 = null,
    },
    tool_intent: struct {
        operation: OperationId,
        attempt: u32,
        parent: ?OperationId = null,
        action: Action,
        expected_digest: ?HexDigest = null,
        slot_index: ?u16 = null,
    },
    tool_finished: struct {
        operation: OperationId,
        attempt: u32,
        parent: ?OperationId = null,
        result: Result,
        display_text: ?[]const u8 = null,
        batch_end: bool = false,
        slot_index: ?u16 = null,
        shell_log: ?ShellLogRecord = null,
    },
    script_checkpoint: struct {
        parent: Ticket,
        input: codemode.Input,
        entries: []const codemode.Entry = &.{},
        cursor: u16 = 0,
        pending: ?ScriptPending = null,
        yielded: bool = false,
        images: []const ImageRef = &.{},
        slots: []const ScriptSlotRecord = &.{},
    },
    configured: struct {
        revision: u64,
        tools: ToolSet,
        model: ?model.Model = null,
        deferred: bool = false,
    },
    compacted: struct {
        through_seq: DecimalU64,
        through_position: usize,
        pins: []const usize = &.{},
        summary: []const u8 = "",
        guard: context.GainGuard = .{},
        instruction_revision: u64 = 0,
    },
    cancel_requested: struct {
        turn: TurnId,
    },
    turn_finished: struct {
        turn: TurnId,
        outcome: Outcome,
        text: []const u8 = "",
        unprocessed: []const InputId = &.{},
    },
    forked: struct {
        source_thread: ThreadId,
        turn: TurnId = TurnId.fromU64(0),
        citations: usize,
        summary: []const u8 = "",
        pins: []const usize = &.{},

        shell_logs: []const ShellLogRecord = &.{},
    },
    citation: struct { thread: ThreadId, reference: DecimalU64 },
    inherited: ForkMessage,
    output_expired: struct {
        target_seq: u64,
        reference: [16]u8,
        digest: HexDigest,
    },
};

pub const PersistedEvent = struct {
    seq: DecimalU64,
    now_ms: DecimalU64 = .{ .value = 0 },
    data: EventData,
};

/// Visible public Event projection delivered via Effect.emit and Thread observers.
/// Internal recovery material never enters this stream.
pub const PublicEvent = union(enum) {
    input_accepted: struct { input: InputId, turn: TurnId, started_turn: bool },
    text_delta: struct { turn: TurnId, text: []const u8 },
    reasoning_delta: struct { turn: TurnId, text: []const u8 },
    tool_progress: struct { ticket: Ticket, text: []const u8 },
    tool_started: struct { ticket: Ticket, name: []const u8, parent: ?OperationId = null },
    tool_finished: struct { ticket: Ticket, outcome: Outcome, parent: ?OperationId = null },
    usage: struct { ticket: Ticket, usage: model.Usage },
    configured: struct { revision: u64 },
    compacted: struct { through_seq: usize },
    turn_finished: struct { turn: TurnId, outcome: Outcome, text: []const u8 = "", unprocessed: []const InputId = &.{} },
};

pub const BlobEntry = struct {
    digest: Digest,
    bytes: []const u8,
};

/// Wire / JSONL representation of one atomic Journal batch (RFC-0004).
pub const BatchLine = struct {
    previous: HexDigest,
    v: u8 = journal_version,
    expectedSeq: DecimalU64,
    endSeq: DecimalU64,
    digest: HexDigest,
    blobs: []const HexDigest = &.{},
    events: []const PersistedEvent,
};

pub const EncodedBatch = struct {
    expected_seq: u64,
    end_seq: u64,
    digest: Digest,
    jsonl: []u8,
};

/// Compute canonical batch digest over expectedSeq, endSeq, canonical events JSON,
/// and ordered blob digests. Excludes Ticket, digest field itself, and retries.
pub fn computeBatchDigest(previous: Digest, expected_seq: u64, end_seq: u64, events_json: []const u8, blob_digests: []const HexDigest) Digest {
    var h = std.crypto.hash.Blake3.init(.{});
    var buf: [16]u8 = undefined;
    std.mem.writeInt(u64, buf[0..8], expected_seq, .big);
    std.mem.writeInt(u64, buf[8..16], end_seq, .big);
    h.update(&buf);
    h.update(&previous);
    h.update(&[_]u8{journal_version});
    var count_buf: [8]u8 = undefined;
    std.mem.writeInt(u64, &count_buf, blob_digests.len, .big);
    h.update(&count_buf);
    for (blob_digests) |b| h.update(&b.bytes);
    h.update(events_json);
    var out: Digest = undefined;
    h.final(&out);
    return out;
}

/// Chain batch digests into a cumulative prefix digest for Checkpoint validation.
pub fn advancePrefixDigest(previous: Digest, batch_digest: Digest) Digest {
    var h = std.crypto.hash.Blake3.init(.{});
    h.update(&previous);
    h.update(&batch_digest);
    var out: Digest = undefined;
    h.final(&out);
    return out;
}

/// Encode a non-empty, sequentially numbered slice of PersistedEvents into a
/// single LF-terminated JSONL line with verified batch digest.
pub fn encodeBatch(gpa: Allocator, previous: Digest, expected_seq: u64, events: []const PersistedEvent, blob_digests: []const HexDigest) !EncodedBatch {
    if (events.len == 0) return error.EmptyBatch;
    var seq = expected_seq;
    for (events) |ev| {
        seq = try std.math.add(u64, seq, 1);
        if (ev.seq.value != seq) return error.InvalidSequence;
    }
    const end_seq = seq;
    const events_json = try std.json.Stringify.valueAlloc(gpa, events, .{ .emit_null_optional_fields = false });
    defer gpa.free(events_json);
    const digest = computeBatchDigest(previous, expected_seq, end_seq, events_json, blob_digests);

    var out = std.Io.Writer.Allocating.init(gpa);
    errdefer out.deinit();
    var j: std.json.Stringify = .{ .writer = &out.writer };
    encodeBatchBody(&j, &out.writer, previous, expected_seq, end_seq, digest, blob_digests, events_json) catch |err| switch (err) {
        error.WriteFailed => return error.OutOfMemory,
    };
    const bytes = try out.toOwnedSlice();
    errdefer gpa.free(bytes);
    if (bytes.len > max_batch_bytes) return error.BatchTooLarge;
    return .{
        .expected_seq = expected_seq,
        .end_seq = end_seq,
        .digest = digest,
        .jsonl = bytes,
    };
}

fn encodeBatchBody(
    j: *std.json.Stringify,
    writer: *std.Io.Writer,
    previous: Digest,
    expected_seq: u64,
    end_seq: u64,
    digest: Digest,
    blob_digests: []const HexDigest,
    events_json: []const u8,
) error{WriteFailed}!void {
    try j.beginObject();
    try j.objectField("v");
    try j.write(journal_version);
    try j.objectField("previous");
    try j.write(HexDigest{ .bytes = previous });
    try j.objectField("expectedSeq");
    try ids.writeDecimalU64(j, expected_seq);
    try j.objectField("endSeq");
    try ids.writeDecimalU64(j, end_seq);
    try j.objectField("digest");
    try j.write(HexDigest{ .bytes = digest });
    if (blob_digests.len != 0) {
        try j.objectField("blobs");
        try j.write(blob_digests);
    }
    try j.objectField("events");
    try writer.writeAll(":");
    try writer.writeAll(events_json);
    j.next_punctuation = .comma;
    try j.endObject();
    try writer.writeByte('\n');
}

/// Validate and decode a single JSONL batch line (with or without trailing LF).
/// Verifies UTF-8, bounded complexity, version, sequential Seq, and batch digest.
pub fn decodeBatch(arena: Allocator, raw_line: []const u8) !BatchLine {
    const line = if (raw_line.len > 0 and raw_line[raw_line.len - 1] == '\n') raw_line[0 .. raw_line.len - 1] else raw_line;
    if (line.len == 0 or line.len >= max_batch_bytes) return error.InvalidRecord;
    if (std.mem.findScalar(u8, line, '\n') != null) return error.InvalidRecord;
    if (!std.unicode.utf8ValidateSlice(line)) return error.InvalidRecord;

    var scanner = std.json.Scanner.initCompleteInput(arena, line);
    defer scanner.deinit();
    var tokens: usize = 0;
    while (true) {
        const tok = scanner.next() catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return error.InvalidRecord,
        };
        if (tok == .end_of_document) break;
        tokens += 1;
        if (scanner.stackHeight() > 48 or tokens > 262144) return error.RecordTooComplex;
    }

    const root = std.json.parseFromSliceLeaky(std.json.Value, arena, line, .{
        .duplicate_field_behavior = .@"error",
        .allocate = .alloc_always,
    }) catch |err| switch (err) {
        error.OutOfMemory => return error.OutOfMemory,
        else => return error.InvalidRecord,
    };
    if (root != .object) return error.InvalidRecord;
    const v = root.object.get("v") orelse return error.InvalidRecord;
    if (v != .integer) return error.InvalidRecord;
    if (v.integer != journal_version) return error.UnsupportedVersion;

    const batch = std.json.parseFromValueLeaky(BatchLine, arena, root, .{
        .allocate = .alloc_always,
        .ignore_unknown_fields = false,
    }) catch |err| switch (err) {
        error.OutOfMemory => return error.OutOfMemory,
        else => return error.InvalidRecord,
    };
    if (batch.events.len == 0) return error.InvalidRecord;
    var seq = batch.expectedSeq.value;
    for (batch.events) |ev| {
        seq = std.math.add(u64, seq, 1) catch return error.Overflow;
        if (ev.seq.value != seq) return error.InvalidSequence;
    }
    if (seq != batch.endSeq.value) return error.InvalidSequence;

    // Re-verify canonical digest against the exact raw events slice.
    const events_slice = extractRawEventsField(line) orelse return error.InvalidRecord;
    const expected_digest = computeBatchDigest(batch.previous.bytes, batch.expectedSeq.value, batch.endSeq.value, events_slice, batch.blobs);
    if (!std.mem.eql(u8, &expected_digest, &batch.digest.bytes)) return error.Corrupt;
    return batch;
}

/// Extract the exact raw JSON array bytes of the top-level `"events"` field.
fn extractRawEventsField(line: []const u8) ?[]const u8 {
    // Locate top-level `"events":[` using a lightweight brace/string scanner.
    var i: usize = 0;
    var depth: usize = 0;
    var in_string = false;
    var escape = false;
    while (i < line.len) : (i += 1) {
        const c = line[i];
        if (in_string) {
            if (escape) {
                escape = false;
            } else if (c == '\\') {
                escape = true;
            } else if (c == '"') {
                in_string = false;
            }
            continue;
        }
        if (c == '"') {
            if (depth == 1 and std.mem.startsWith(u8, line[i..], "\"events\"")) {
                var j = i + "\"events\"".len;
                while (j < line.len and (line[j] == ' ' or line[j] == '\t')) : (j += 1) {}
                if (j >= line.len or line[j] != ':') return null;
                j += 1;
                while (j < line.len and (line[j] == ' ' or line[j] == '\t')) : (j += 1) {}
                if (j >= line.len or line[j] != '[') return null;
                const start = j;
                var arr_depth: usize = 0;
                var s = false;
                var esc = false;
                while (j < line.len) : (j += 1) {
                    const ch = line[j];
                    if (s) {
                        if (esc) {
                            esc = false;
                        } else if (ch == '\\') {
                            esc = true;
                        } else if (ch == '"') {
                            s = false;
                        }
                        continue;
                    }
                    if (ch == '"') {
                        s = true;
                    } else if (ch == '[' or ch == '{') {
                        arr_depth += 1;
                    } else if (ch == ']' or ch == '}') {
                        arr_depth -= 1;
                        if (arr_depth == 0) return line[start .. j + 1];
                    }
                }
                return null;
            }
            in_string = true;
        } else if (c == '{' or c == '[') {
            depth += 1;
        } else if (c == '}' or c == ']') {
            if (depth == 0) return null;
            depth -= 1;
        }
    }
    return null;
}

/// Rebuildable JSON Checkpoint cache (RFC-0004).
/// Never authoritative; discarded if missing, corrupt, unknown version or mismatched.
pub const Checkpoint = struct {
    checksum: HexDigest = .{ .bytes = @splat(0) },
    v: u8 = checkpoint_version,
    threadId: ThreadId,
    endSeq: DecimalU64,
    prefixDigest: HexDigest,
    nowMs: DecimalU64 = .{ .value = 0 },
    maxInputId: DecimalU64 = .{ .value = 0 },
    turn: DecimalU64 = .{ .value = 0 },
    operation: DecimalU64 = .{ .value = 0 },
    attempt: u32 = 1,
    configRevision: DecimalU64 = .{ .value = 0 },
    phase: Phase = .idle,
    cancelling: bool = false,
    model: model.Model = .{},
    nextModel: ?model.Model = null,
    tools: ToolSet = .{},
    retry: Retry = .{},
    historyBoundary: usize = 0,
    throughSeq: DecimalU64 = .{ .value = 0 },
    throughPosition: usize = 0,
    locations: []const Location = &.{},
    responseSeq: DecimalU64 = .{ .value = 0 },
    pins: []const usize = &.{},
    summary: []const u8 = "",
    guard: context.GainGuard = .{},
    instructionRevision: u64 = 0,
    measurement: ?MeasurementRecord = null,
    consumed: usize = 0,
    /// Nonzero for native caches that omit summarized messages.
    omittedThrough: usize = 0,
    archive: ?[]const ArchivePoint = null,

    /// Pinned messages in position order, followed by the retained suffix.
    messages: []const Message = &.{},
    inherited: []const InheritedEntry = &.{},
    receipts: []const Receipt = &.{},
    queuedIds: []const InputId = &.{},
    actions: []const Action = &.{},
    origins: []const model.Origin = &.{},
    nextAction: usize = 0,
    parallel: []const ScriptSlotRecord = &.{},
    actual: ?Result = null,
    script: ?struct {
        parent: Ticket,
        input: codemode.Input,
        entries: []const codemode.Entry = &.{},
        cursor: u16 = 0,
        pending: ?ScriptPending = null,
        images: []const ImageRef = &.{},
    } = null,
    shellLogs: []const ShellLogRecord = &.{},
    expectedFileDigest: ?HexDigest = null,

    pub const ArchivePoint = struct {
        position: usize = 0,
        seq: DecimalU64 = .{ .value = 0 },
        prefix: HexDigest = .{ .bytes = @splat(0) },
        tools: ToolSet = .{},
    };

    pub const InheritedEntry = struct { seq: usize, source: Source };
    pub const MeasurementRecord = struct {
        basis: DecimalU64,
        inputEnd: usize,
        tokens: u64,
        assistant: bool,
        calls: usize,
    };

    pub fn encode(self: Checkpoint, gpa: Allocator) ![]u8 {
        var cp = self;
        cp.checksum.bytes = @splat(0);
        const bytes = try std.json.Stringify.valueAlloc(gpa, cp, .{ .emit_null_optional_fields = false });
        const start = "{\"checksum\":\"".len;
        var digest: Digest = undefined;
        std.crypto.hash.Blake3.hash(bytes[start + 64 ..], &digest, .{});
        bytes[start..][0..64].* = std.fmt.bytesToHex(digest, .lower);
        errdefer gpa.free(bytes);
        if (bytes.len > max_checkpoint_bytes) return error.CheckpointTooLarge;
        return bytes;
    }

    pub fn decode(arena: Allocator, bytes: []const u8, expected_thread: ThreadId) !Checkpoint {
        if (bytes.len == 0 or bytes.len > max_checkpoint_bytes) return error.Corrupt;
        if (!std.unicode.utf8ValidateSlice(bytes)) return error.Corrupt;
        var scanner = std.json.Scanner.initCompleteInput(arena, bytes);
        defer scanner.deinit();
        var tokens: usize = 0;
        while (true) {
            const tok = scanner.next() catch |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                else => return error.Corrupt,
            };
            if (tok == .end_of_document) break;
            tokens += 1;
            if (scanner.stackHeight() > 48 or tokens > 262144) return error.Corrupt;
        }
        const root = std.json.parseFromSliceLeaky(std.json.Value, arena, bytes, .{
            .duplicate_field_behavior = .@"error",
            .allocate = .alloc_always,
        }) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return error.Corrupt,
        };
        if (root != .object) return error.Corrupt;
        const v = root.object.get("v") orelse return error.Corrupt;
        if (v != .integer) return error.Corrupt;
        if (v.integer != checkpoint_version) return error.UnsupportedVersion;
        const cp = std.json.parseFromValueLeaky(Checkpoint, arena, root, .{
            .allocate = .alloc_always,
            .ignore_unknown_fields = false,
        }) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return error.Corrupt,
        };
        const prefix = "{\"checksum\":\"";
        if (bytes.len < prefix.len + 64 or !std.mem.startsWith(u8, bytes, prefix)) return error.Corrupt;
        var digest: Digest = undefined;
        std.crypto.hash.Blake3.hash(bytes[prefix.len + 64 ..], &digest, .{});
        if (!std.mem.eql(u8, &digest, &cp.checksum.bytes)) return error.Corrupt;
        if (cp.threadId != expected_thread) return error.WrongThread;
        if (cp.retry.count > Retry.max_retries or cp.retry.spent_ms > Retry.max_wait_ms) return error.Corrupt;
        return cp;
    }
};

const testing = std.testing;

test "JSONL batch round-trip, digest integrity and strict rejection of bad lines" {
    const gpa = testing.allocator;
    const events = [_]PersistedEvent{
        .{
            .seq = .{ .value = 1 },
            .now_ms = .{ .value = 10 },
            .data = .{ .input_accepted = .{
                .input = InputId.fromU64(1),
                .turn = TurnId.fromU64(1),
                .text = "Hello",
                .started_turn = true,
            } },
        },
        .{
            .seq = .{ .value = 2 },
            .now_ms = .{ .value = 10 },
            .data = .{ .request_prepared = .{
                .operation = OperationId.fromU64(1),
                .turn = TurnId.fromU64(1),
                .inputs = &.{InputId.fromU64(1)},
            } },
        },
    };
    const encoded = try encodeBatch(gpa, @splat(0), 0, &events, &.{});
    defer gpa.free(encoded.jsonl);
    try testing.expect(encoded.jsonl[encoded.jsonl.len - 1] == '\n');
    try testing.expectEqual(2, encoded.end_seq);

    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const decoded = try decodeBatch(arena.allocator(), encoded.jsonl);
    try testing.expectEqual(0, decoded.expectedSeq.value);
    try testing.expectEqual(2, decoded.endSeq.value);
    try testing.expectEqual(2, decoded.events.len);
    try testing.expectEqualStrings("Hello", decoded.events[0].data.input_accepted.text);
    try testing.expectEqualSlices(u8, &encoded.digest, &decoded.digest.bytes);

    // Tampered payload fails digest check
    const tampered = try gpa.dupe(u8, encoded.jsonl);
    defer gpa.free(tampered);
    const idx = std.mem.indexOf(u8, tampered, "Hello").?;
    tampered[idx] = 'J';
    try testing.expectError(error.Corrupt, decodeBatch(arena.allocator(), tampered));

    // Unknown version rejected
    try testing.expectError(error.UnsupportedVersion, decodeBatch(arena.allocator(), "{\"v\":9,\"expectedSeq\":\"0\",\"endSeq\":\"1\",\"digest\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"events\":[]}\n"));
    // Non-sequential seq rejected
    var bad_seq = events;
    bad_seq[1].seq.value = 3;
    try testing.expectError(error.InvalidSequence, encodeBatch(gpa, @splat(0), 0, &bad_seq, &.{}));
}

test "fuzz JSONL batch and JSON checkpoint decoders" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(testing.allocator);
            defer arena.deinit();
            var buf: [1024]u8 = undefined;
            const bytes = buf[0..smith.slice(&buf)];
            _ = decodeBatch(arena.allocator(), bytes) catch {};
            _ = Checkpoint.decode(arena.allocator(), bytes, ThreadId.fromU128(1)) catch {};
        }
    }.check, .{});
}
