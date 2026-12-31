//! Grouped Thread state types and mutually exclusive lifecycle phases.
const std = @import("std");
const ids = @import("../ids.zig");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const stream = @import("../model/stream.zig");
const environment = @import("environment.zig");
const Env = @import("../env.zig").ExecutionEnv;
const window = @import("window.zig");
const schedule = @import("schedule.zig");
const projection = @import("../context.zig");
const tools = @import("../tools.zig");
const changes = @import("commit.zig");
const storage = @import("../storage.zig");
const event = @import("../event.zig");
const Effect = @import("../effect.zig").Effect;
const wire = @import("../message/wire.zig");
const input_data = @import("prompt.zig");
const Allocator = std.mem.Allocator;
const Arena = std.heap.ArenaAllocator;
const Entry = storage.Entry;
const Ticket = ids.Ticket;

pub const default_system = "You are Octoii, a coding agent. Help users understand, change, and verify code.";
pub const Prompt = input_data.Prompt;

pub const Options = struct {
    id: ids.ThreadId,
    model: model.ModelRef,
    instructions: []const u8 = default_system,
    source: ?[]const u8 = null,
    model_options: model.ModelOptions = .{},
    images: model.ImageInput = .all,
    compaction_model: ?model.Binding = null,
    context_window: ?u32 = null,
    max_output_tokens: ?u32 = null,
    reserve_tokens: u32 = 16384,
    keep_recent_tokens: u32 = 20000,
    retry_policy: model.RetryPolicy = .{},
    durable: bool = false,
    env: ?Env = null,
    hooks: tools.Hooks = .{},
    code_mode: bool = false,
    disabled_tools: []const []const u8 = &.{},
    output_retention_days: ?u32 = null,
    output_directory: ?[]const u8 = null,
    external_tools: []const tools.ToolDefinition = &.{},
    offline_namespaces: []const []const u8 = &.{},
};

pub const ConfigPatch = struct {
    timestamp: u64,
    binding: ?model.Binding = null,
    inherit: bool = false,
    reasoning: ?model.Reasoning = null,
    reserve_tokens: ?u32 = null,
    keep_recent_tokens: ?u32 = null,
    disabled_tools: ?[]const []const u8 = null,
    clear: []const Field = &.{},
    pub const Field = enum { reasoning, reserveTokens, keepRecentTokens, disabledTools };

    pub fn apply(patch: ConfigPatch, current: storage.ThreadConfig) !storage.ThreadConfig {
        if (patch.inherit and patch.binding == null) return error.InvalidConfig;
        var result = current;
        if (patch.clear.len > std.EnumSet(Field).len) return error.InvalidConfig;
        var fields = std.EnumSet(Field).empty;
        for (patch.clear) |key| {
            if (fields.contains(key)) return error.InvalidConfig;
            fields.insert(key);
        }
        var changed = patch.binding != null;
        inline for (.{ "reasoning", "reserve_tokens", "keep_recent_tokens", "disabled_tools" }) |key| {
            const clear = fields.contains(@field(Field, wire.key(key)));
            const value = @field(patch, key);
            if (clear and value != null) return error.InvalidConfig;
            if (clear or value != null) {
                @field(result, key) = value;
                changed = true;
            }
        }
        if (!changed or result.reserve_tokens == 0) return error.InvalidConfig;
        result.revision = try std.math.add(u64, current.revision, 1);
        return result;
    }
};

pub const Output = union(enum) { event: event.Event, effect: Effect };
pub const ThreadStatus = enum { idle, running, waiting };

pub const Active = struct {
    preview_bytes: ?u32 = null,
    config_revision: u64,
    model: model.ModelRef,
    source: ?[]const u8,
    turn: ids.EntryId,
    ticket: Ticket,
    retry_at: ?u64 = null,
    options: model.ModelOptions,
    policy: model.RetryPolicy,
    tool: ?tools.Frame = null,
    reads: ?tools.Reads = null,
    assistant: ?ids.EntryId = null,
    response: stream.Stream = .{},

    pub fn cancelling(self: Active) bool {
        if (self.reads) |reads| return reads.cancelling;
        return self.tool != null and self.tool.?.cancelling;
    }
};

pub const Settings = struct {
    model: model.ModelRef,
    instructions: []const u8,
    source: ?[]const u8,
    model_options: model.ModelOptions,
    inherited_options: model.ModelOptions,
    inherited_reserve: u32,
    inherited_keep: u32,
    limits: schedule.Limits,
    config: storage.ThreadConfig = .{},
    control: storage.Control = .{},
    images: model.ImageInput,
    compaction_model: ?model.Binding,
    after_restore: ?struct { conversation: model.Binding, compaction: ?model.Binding } = null,
    retry_policy: model.RetryPolicy,
    durable: bool,
    hooks: tools.Hooks,
    disabled_tools: []const []const u8,
    output_retention_days: ?u32,
    output_directory: ?[]const u8,

    pub fn conversationBinding(self: *const Settings) model.Binding {
        return .{ .ref = self.model, .source = self.source, .context_window = self.limits.context_window, .max_output_tokens = self.limits.max_output_tokens, .options = self.model_options, .images = self.images };
    }

    pub fn summaryBinding(self: *const Settings) model.Binding {
        return self.compaction_model orelse self.conversationBinding();
    }

    pub fn bind(self: *Settings, next: model.Binding) void {
        self.model = next.ref;
        self.source = next.source;
        self.limits.context_window = next.context_window;
        self.limits.max_output_tokens = next.max_output_tokens;
        self.model_options = next.options;
        self.images = next.images;
    }

    pub fn applyPreferences(self: *Settings) void {
        self.model_options = self.config.options(self.inherited_options);
        self.limits.reserve_tokens = self.config.reserve_tokens orelse self.inherited_reserve;
        self.limits.keep_recent_tokens = self.config.keep_recent_tokens orelse self.inherited_keep;
    }
};

pub const Capabilities = struct {
    env: ?Env,
    arena: Arena,
    registry: ?Arena = null,
    catalog: tools.Catalog = .{},
    filtered: ?tools.Catalog = null,
    offline_namespaces: []const []const u8 = &.{},
    declared: environment.Declared = .{},
    system: projection.System = .{},
    baseline: bool = false,
    refresh: bool = true,

    pub fn available(self: *const Capabilities) tools.Catalog {
        return self.filtered orelse self.catalog;
    }

    pub fn deinit(self: *Capabilities) void {
        self.arena.deinit();
        if (self.registry) |*owner| owner.deinit();
    }
};

pub const StoreState = struct {
    position: storage.Position = .{},
    sequence: ids.IdSequence = .{},
    usage: model.UsageTotals = .{},
    compaction: ?storage.Location = null,
    window_start: storage.Location = .{},
    history_bytes: usize = 0,
    code_store: []const u8 = "{}",
    owners: std.ArrayList(Arena) = .empty,
    entries: std.ArrayList(Entry) = .empty,
    context: std.ArrayList(msg.Message) = .empty,
    steering: std.ArrayList(Entry) = .empty,
    steering_bytes: usize = 0,
    archived: std.ArrayList(window.Receipt) = .empty,

    pub fn clearSteering(self: *StoreState) void {
        self.steering.clearRetainingCapacity();
        self.steering_bytes = 0;
    }

    pub fn deinit(self: *StoreState, gpa: Allocator) void {
        self.archived.deinit(gpa);
        for (self.owners.items) |*owner| owner.deinit();
        self.owners.deinit(gpa);
        self.entries.deinit(gpa);
        self.steering.deinit(gpa);
        self.context.deinit(gpa);
    }
};

pub const Phase = union(enum) {
    idle,
    active: Active,
    summarizing: Summarizing,
    preparing: Preparing,

    pub const Summarizing = struct {
        job: storage.SummaryJob,
        turn: ?ids.EntryId = null,
        stream: stream.Stream = .{},
    };

    pub const Preparing = struct {
        turn: ids.EntryId,
        ticket: ?Ticket = null,
    };

    pub fn turn(self: Phase) ?ids.EntryId {
        return switch (self) {
            .idle => null,
            .active => |a| a.turn,
            .summarizing => |s| s.turn,
            .preparing => |p| p.turn,
        };
    }

    pub fn preparingTurn(self: Phase) ?ids.EntryId {
        return switch (self) {
            .preparing => |p| p.turn,
            .summarizing => |s| s.turn,
            .idle, .active => null,
        };
    }

    pub fn summaryJob(self: Phase) ?storage.SummaryJob {
        return if (self == .summarizing) self.summarizing.job else null;
    }

    pub fn deinit(self: *Phase, gpa: Allocator) void {
        switch (self.*) {
            .active => |*a| a.response.deinit(gpa),
            .summarizing => |*s| s.stream.deinit(gpa),
            .idle, .preparing => {},
        }
        self.* = .idle;
    }
};

pub const PendingPrompt = struct {
    arena: Arena,
    ticket: Ticket,
    prompt: Prompt,
};

pub const Exchange = union(enum) {
    none,
    commit: changes.Pending,
    restore: u64,
    lookup: PendingPrompt,
    discover: PendingPrompt,

    pub fn deinit(self: *Exchange) void {
        switch (self.*) {
            .commit => |*p| p.deinit(),
            .lookup, .discover => |*q| q.arena.deinit(),
            .none, .restore => {},
        }
        self.* = .none;
    }
};

pub const Runtime = struct {
    attachment_arena: Arena,
    request_arena: Arena,
    vm: @import("../codemode.zig").Session = .{},
    pump: ?u64 = null,
    revoking: bool = false,
    progress: std.ArrayList(u8) = .empty,
    batch: std.ArrayList(Output) = .empty,
    outputs: [32]Output = undefined,
    paths: [1][]const u8 = undefined,
    retained_paths: [128][]const u8 = undefined,
    child_paths: [tools.Reads.limit][1][]const u8 = undefined,

    pub fn deinit(self: *Runtime, gpa: Allocator) void {
        self.vm.reset(gpa);
        self.attachment_arena.deinit();
        self.request_arena.deinit();
        self.batch.deinit(gpa);
        self.progress.deinit(gpa);
    }
};
