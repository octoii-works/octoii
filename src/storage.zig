//! RFC-0004. Storage operations borrow bytes until the next driver input.
const std = @import("std");
const ids = @import("ids.zig");
const msg = @import("message.zig");
const model = @import("model.zig");
const wire = @import("message/wire.zig");

pub const Position = struct {
    revision: u64 = 0,
    segment: u32 = 1,
    offset: u64 = 0,

    pub fn advance(self: Position, entries: []const Entry) !Position {
        var bytes: u64 = 0;
        for (entries) |entry| bytes = try std.math.add(u64, bytes, try entry.lineSize());
        var next = self;
        next.revision = try std.math.add(u64, self.revision, 1);
        if (self.offset != 0 and bytes != 0 and try std.math.add(u64, self.offset, bytes) > 8 * 1024 * 1024) {
            next.segment = try std.math.add(u32, self.segment, 1);
            next.offset = 0;
        }
        next.offset = try std.math.add(u64, next.offset, bytes);
        return next;
    }
};

pub const AttemptStatus = enum { completed, failed, cancelled, interrupted };
pub const TurnStatus = enum { completed, failed, cancelled };
pub const TurnEnd = struct {
    turn: ids.EntryId,
    status: TurnStatus,
    unprocessed: []const ids.EntryId = &.{},
};

pub const Location = struct {
    segment: u32 = 1,
    offset: u64 = 0,

    pub fn before(self: Location, other: Location) bool {
        return self.segment < other.segment or (self.segment == other.segment and self.offset < other.offset);
    }
    pub fn jsonStringify(self: Location, out: *std.json.Stringify) std.json.Stringify.Error!void {
        var buf: [20]u8 = undefined;
        try out.write(.{ .segment = self.segment, .offset = std.fmt.bufPrint(&buf, "{d}", .{self.offset}) catch unreachable });
    }
};

/// An accepted turn whose next conversation request has not been issued.
pub const Preparation = struct {
    turn: ids.EntryId,
    steering: []const Entry = &.{},
};

/// Bounded scheduling state for the current turn, including a frozen overflow retry.
pub const Control = struct {
    requested: ?u32 = null,
    overflow: bool = false,
    low_returns: u8 = 0,
    pause_until: u64 = 0,

    pub const low_return_limit = 3;
};
pub const Reason = enum { standalone, manual, automatic, overflow };
pub const SummaryJob = struct {
    config_revision: u64 = 0,
    start: u32 = 0,
    end: u32,
    previous: ?[]const u8 = null,
    first_id: ?ids.CallId = null,
    reason: Reason = .standalone,
    before: u64 = 0,
    retry_policy: model.RetryPolicy = .{},
    retry_at: ?u64 = null,
    invalidated: bool = false,
    ticket: ids.Ticket,
    binding: model.Binding,
    count: u32,
    from: Location,
};

pub const Entry = struct {
    // Derived from the physical line, never written into the record.
    location: Location = .{},
    id: ids.EntryId,
    timestamp: u64,
    turn: ?ids.EntryId,
    request_id: ?ids.RequestId = null,
    data: union(enum) {
        message: msg.Message,
        turn_end: TurnEnd,
        compaction: struct { summary: []const u8, from: Location },
        usage: struct { summary: bool = false, status: AttemptStatus = .failed, ticket: ids.Ticket, model: model.ModelRef, usage: model.Usage },
    },

    pub fn lineSize(self: Entry) !u64 {
        var scratch: [256]u8 = undefined;
        var counter = std.Io.Writer.Discarding.init(&scratch);
        var out: std.json.Stringify = .{ .writer = &counter.writer };
        try self.write(&out);
        return counter.fullCount() + 1;
    }

    pub fn write(self: Entry, out: *std.json.Stringify) !void {
        try out.beginObject();
        try out.objectField("id");
        try out.write(self.id);
        try out.objectField("timestamp");
        try out.write(self.timestamp);
        try out.objectField("type");
        try out.write(@tagName(self.data));
        if (self.turn) |turn| {
            try out.objectField("turn");
            try out.write(turn);
        }
        if (self.request_id) |key| {
            try out.objectField("requestId");
            try out.write(key);
        }
        switch (self.data) {
            .message => |m| {
                try out.objectField("message");
                try wire.writeTagged(out, m, "role");
            },
            .turn_end => |end| {
                try out.objectField("status");
                try out.write(end.status);
                if (end.unprocessed.len != 0) {
                    try out.objectField("unprocessed");
                    try out.write(end.unprocessed);
                }
            },
            .compaction => |c| {
                try out.objectField("summary");
                try out.write(c.summary);
                try out.objectField("from");
                try out.write(c.from);
            },
            .usage => |attempt| {
                try out.objectField("callId");
                try out.write(attempt.ticket.id);
                try out.objectField("attempt");
                try out.write(attempt.ticket.attempt);
                try out.objectField("model");
                try out.write(attempt.model);
                try out.objectField("purpose");
                try out.write(if (attempt.summary) "summary" else "conversation");
                try out.objectField("status");
                try out.write(@tagName(attempt.status));
                try out.objectField("usage");
                try out.beginObject();
                try wire.writeFields(out, attempt.usage);
                try out.endObject();
            },
        }
        try out.endObject();
    }
};

pub const Execution = struct {
    preview_bytes: ?u32 = null,
    config_revision: u64 = 0,
    turn: ids.EntryId,
    ticket: ids.Ticket,
    cutoff: ids.EntryId,
    model: model.ModelRef,
    steering: []const Entry = &.{},
    retry_at: ?u64 = null,
    retry_policy: model.RetryPolicy = .{},
    options: model.ModelOptions = .{},
    source: ?[]const u8 = null,
    cancelling: bool = false,
    binding: ?[]const u8 = null,
    tool: ?@import("tools.zig").Frame = null,
    reads: ?@import("tools.zig").Reads = null,
};

pub const Blob = struct {
    digest: [32]u8,
    size: usize,
    pub fn of(bytes: []const u8) ?Blob {
        if (std.mem.eql(u8, bytes, "{}")) return null;
        var result: Blob = .{ .digest = undefined, .size = bytes.len };
        std.crypto.hash.Blake3.hash(bytes, &result.digest, .{});
        return result;
    }
};

pub const ThreadConfig = struct {
    revision: u64 = 0,
    model: ?model.ModelRef = null,
    reasoning: ?model.Reasoning = null,
    reserve_tokens: ?u32 = null,
    keep_recent_tokens: ?u32 = null,

    disabled_tools: ?[]const []const u8 = null,

    pub fn disabled(self: ThreadConfig, name: []const u8) bool {
        for (self.disabled_tools orelse return false) |item| if (std.mem.eql(u8, item, name)) return true;
        return false;
    }

    pub fn ownDisabled(self: *ThreadConfig, a: std.mem.Allocator) !void {
        const list = self.disabled_tools orelse return;
        if (list.len > 1024) return error.InvalidTools;
        const owned = try a.alloc([]const u8, list.len);
        var seen: std.StringHashMapUnmanaged(void) = .empty;
        for (list, owned) |name, *dest| {
            if (name.len == 0 or name.len > 256 or !std.unicode.utf8ValidateSlice(name) or
                (try seen.getOrPut(a, name)).found_existing) return error.InvalidTools;
            dest.* = try a.dupe(u8, name);
        }
        self.disabled_tools = if (list.len == 0) null else owned;
    }

    pub fn empty(self: ThreadConfig) bool {
        return self.disabled_tools == null and self.model == null and self.reasoning == null and self.reserve_tokens == null and self.keep_recent_tokens == null;
    }

    pub fn options(self: ThreadConfig, base: model.ModelOptions) model.ModelOptions {
        return .{ .reasoning = self.reasoning orelse base.reasoning, .max_output_tokens = base.max_output_tokens };
    }
};

pub const State = struct {
    config: ThreadConfig = .{},
    code_store: ?Blob = null,
    id: ids.ThreadId,
    position: Position,
    next_id: u64,
    updated_at: u64,
    usage: model.UsageTotals,
    execution: ?Execution,
    compaction: ?Location = null,
    summary: ?SummaryJob = null,
    preparation: ?Preparation = null,
    control: Control = .{},
};

/// The host must publish these exact bytes, not re-encode the candidate.
pub const Append = struct { parent: ids.CallId, offset: usize, bytes: []const u8 };
pub const Attachment = struct {
    pub const Kind = enum { image, output };
    kind: Kind,
    digest: [32]u8,
    bytes: []const u8,
    path: ?[]const u8 = null,

    pub fn init(kind: Kind, bytes: []const u8) Attachment {
        var hash: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(bytes, &hash, .{});
        return .{ .kind = kind, .digest = hash, .bytes = bytes };
    }
    pub fn directory(kind: Kind) []const u8 {
        return if (kind == .image) "images" else "outputs";
    }
};

pub const outputs = @import("storage/outputs.zig");
pub const Commit = struct {
    /// A stage is durable but invisible until the final commit publishes State.
    stage: bool = false,
    fork_prefix: []const Blob = &.{},
    /// Copy these dependencies from the parent before publishing a fork.
    imports: []const outputs.Import = &.{},
    attachments: []const Attachment = &.{},
    execution_log: ?Append = null,
    code_store: ?[]const u8 = null,
    id: ids.ThreadId,
    ticket: ids.Ticket,
    expected: ?Position,
    position: Position,
    state: []const u8,
    history: []const u8,

    pub fn receipt(self: Commit) Receipt {
        return .{ .ticket = self.ticket, .expected = self.expected, .position = self.position };
    }

    pub fn start(self: Commit) u64 {
        const base = self.expected orelse return 0;
        return if (base.segment == self.position.segment) base.offset else 0;
    }
};

pub const Receipt = struct {
    ticket: ids.Ticket,
    expected: ?Position,
    position: Position,
};

pub const Failure = struct {
    ticket: ids.Ticket,
    /// A host can stop retrying a definitively unpublished prompt. Unknown
    /// outcomes always require verification before any such decision.
    kind: enum { unpublished, unknown, output_unavailable },
    retry: bool = true,
};

pub const Lookup = struct { key: []const u8, before: Location, position: Position };
pub const Load = struct {
    lookup: ?Lookup = null,
    id: ids.ThreadId,
    ticket: ids.Ticket,
    verify: ?Commit = null,
};

pub const Snapshot = struct {
    execution_log: ?[]const u8 = null,
    code_store: ?[]const u8 = null,
    start: Location = .{},
    state: []const u8,
    segments: []const []const u8,
};

pub const Loaded = struct {
    ticket: ids.Ticket,
    result: union(enum) {
        lookup: ?[]const u8,
        /// A receipt lookup could not establish whether the key exists.
        failed,
        snapshot: Snapshot,
        verified: Receipt,
        unpublished,
    },
};

pub const codec = @import("storage/codec.zig");

test {
    _ = @import("storage/tests.zig");
    if (@import("builtin").os.tag != .wasi) _ = @import("storage/recovery_tests.zig");
}

/// Optional host-side dispatch interface. Low-level drivers may handle the
/// two effects directly. A backend must outlive all calls through this view.
pub const Store = struct {
    context: *anyopaque,
    load_fn: *const fn (*anyopaque, std.mem.Allocator, Load) anyerror!Loaded,
    commit_fn: *const fn (*anyopaque, std.mem.Allocator, Commit) anyerror!Receipt,

    pub fn init(backend: anytype) Store {
        const Adapter = struct {
            fn read(ptr: *anyopaque, arena: std.mem.Allocator, request: Load) !Loaded {
                const target: @TypeOf(backend) = @ptrCast(@alignCast(ptr));
                return target.load(arena, request);
            }

            fn write(ptr: *anyopaque, arena: std.mem.Allocator, candidate: Commit) !Receipt {
                const target: @TypeOf(backend) = @ptrCast(@alignCast(ptr));
                return target.commit(arena, candidate);
            }
        };
        return .{ .context = backend, .load_fn = Adapter.read, .commit_fn = Adapter.write };
    }

    pub fn load(self: Store, arena: std.mem.Allocator, request: Load) !Loaded {
        return self.load_fn(self.context, arena, request);
    }

    pub fn commit(self: Store, arena: std.mem.Allocator, candidate: Commit) !Receipt {
        return self.commit_fn(self.context, arena, candidate);
    }
};
