//! One serial driver per Thread. Inputs are borrowed only for the call.
//! Output slices and nested payloads are valid until the next step or deinit.
const std = @import("std");
const ids = @import("ids.zig");
const msg = @import("message.zig");
const model = @import("model.zig");
const stream = @import("model/stream.zig");
const environment = @import("thread/environment.zig");
const Env = @import("env.zig").ExecutionEnv;
const window = @import("thread/window.zig");
const continuation = @import("thread/continuation.zig");
const schedule = @import("thread/schedule.zig");
const prepare = @import("thread/prepare.zig");
const projection = @import("context.zig");
const discovery = @import("env/discovery.zig");
const dispatch = @import("thread/dispatch.zig");
const tools = @import("tools.zig");
const changes = @import("thread/commit.zig");
const storage = @import("storage.zig");
const event = @import("event.zig");
const Effect = @import("effect.zig").Effect;
const Allocator = std.mem.Allocator;
const Arena = std.heap.ArenaAllocator;
const Entry = storage.Entry;
const Ticket = ids.Ticket;
pub const default_system = "You are Octoii, a coding agent. Help users understand, change, and verify code.";
const max_steering = 128;
const max_key_bytes = 1024;
const max_steering_bytes = 4 * 1024 * 1024;
const wire = @import("message/wire.zig");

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
    env: ?@import("env.zig").ExecutionEnv = null,
    hooks: tools.Hooks = .{},
    code_mode: bool = false,
    disabled_tools: []const []const u8 = &.{},
    output_retention_days: ?u32 = null,
    output_directory: ?[]const u8 = null,
    external_tools: []const tools.ToolDefinition = &.{},
    offline_namespaces: []const []const u8 = &.{},
};

const input_data = @import("thread/prompt.zig");
pub const Prompt = input_data.Prompt;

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

    fn apply(patch: ConfigPatch, current: storage.ThreadConfig) !storage.ThreadConfig {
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

pub const Input = union(enum) {
    configure: ConfigPatch,
    resume_binding: struct { timestamp: u64, ticket: Ticket },
    wake: struct { ticket: Ticket, timestamp: u64 },
    loaded: storage.Loaded,
    committed: storage.Receipt,
    commit_failed: storage.Failure,
    compact: struct { timestamp: u64, keep_recent_tokens: u32 = 20000 },
    cancel_compaction: struct { id: ids.CallId, timestamp: u64 },
    prompt: Prompt,
    discovered: discovery.Discovery,
    model_event: stream.ModelEvent,
    tool_result: tools.ToolResult,
    tool_progress: tools.Progress,
    hook_resolved: tools.HookResolution,
    transformed: tools.Transformed,
    cancel: struct { turn: ids.EntryId, timestamp: u64 },
};
pub const Output = union(enum) { event: event.Event, effect: Effect };
pub const ThreadStatus = enum { idle, running, waiting };

const Active = struct {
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
    provisional: ?Entry = null,

    assistant: ?ids.EntryId = null,
    response: stream.Stream = .{},

    fn cancelling(self: Active) bool {
        if (self.reads) |reads| return reads.cancelling;
        return self.tool != null and self.tool.?.cancelling;
    }
};

pub const Thread = struct {
    gpa: Allocator,
    id: ids.ThreadId,
    model: model.ModelRef,
    instructions: []const u8,
    source: ?[]const u8,
    model_options: model.ModelOptions,
    inherited_options: model.ModelOptions,
    inherited_reserve: u32,
    inherited_keep: u32,
    limits: schedule.Limits,
    control: storage.Control = .{},
    config: storage.ThreadConfig = .{},
    images: model.ImageInput,
    compaction_model: ?model.Binding,
    after_restore: ?struct { conversation: model.Binding, compaction: ?model.Binding } = null,
    retry_policy: model.RetryPolicy,
    durable: bool,
    hooks: tools.Hooks,
    catalog: tools.Catalog,
    offline_namespaces: []const []const u8 = &.{},
    filtered: ?tools.Catalog = null,
    revoking: bool = false,
    disabled_tools: []const []const u8,
    attachment_arena: Arena,
    request_arena: Arena,
    output_retention_days: ?u32,
    output_directory: ?[]const u8,
    code_store: []const u8 = "{}",
    env: ?Env,
    environment_arena: Arena,
    candidate: ?environment.Candidate = null,
    ready_system: ?projection.System = null,
    declared: environment.Declared = .{},
    system: projection.System = .{},
    archived: std.ArrayList(window.Receipt) = .empty,
    lookup: ?struct { arena: Arena, ticket: Ticket, prompt: Prompt } = null,
    window_start: storage.Location = .{},
    initial: ?struct { arena: Arena, ticket: Ticket, prompt: Prompt } = null,
    refresh: bool = true,
    paths: [1][]const u8 = undefined,
    retained_paths: [128][]const u8 = undefined,
    pending: ?changes.Pending = null,
    loading: ?u64 = null,
    usage: model.UsageTotals = .{},
    compaction: ?storage.Location = null,
    summary: ?storage.SummaryJob = null,
    preparing: ?ids.EntryId = null,
    preparation_ticket: ?Ticket = null,
    summary_stream: stream.Stream = .{},
    baseline: bool = false,
    history_bytes: usize = 0,
    sequence: ids.IdSequence = .{},
    position: storage.Position = .{},
    active: ?Active = null,
    owners: std.ArrayList(Arena) = .empty,
    entries: std.ArrayList(Entry) = .empty,
    steering: std.ArrayList(Entry) = .empty,
    steering_bytes: usize = 0,
    context: std.ArrayList(msg.Message) = .empty,
    progress: std.ArrayList(u8) = .empty,
    outputs: [32]Output = undefined,
    child_paths: [tools.Reads.limit][1][]const u8 = undefined,
    pump: ?u64 = null,
    registry: ?Arena = null,
    vm: @import("codemode.zig").Session = .{},
    batch: std.ArrayList(Output) = .empty,

    pub fn available(self: *const Thread) tools.Catalog {
        return self.filtered orelse self.catalog;
    }

    pub fn summaryBinding(self: *const Thread) model.Binding {
        return self.compaction_model orelse self.conversationBinding();
    }

    fn conversationBinding(self: *const Thread) model.Binding {
        return .{ .ref = self.model, .source = self.source, .context_window = self.limits.context_window, .max_output_tokens = self.limits.max_output_tokens, .options = self.model_options, .images = self.images };
    }

    fn cloneCompaction(a: Allocator, binding: ?model.Binding) !?model.Binding {
        const target = binding orelse return null;
        if (target.context_window == null) return error.InvalidLimits;
        return try target.clone(a);
    }

    pub fn init(gpa: Allocator, options: Options) !Thread {
        _ = try ids.ThreadId.parse(&options.id.hex());
        if (options.instructions.len > 1024 * 1024 or !std.unicode.utf8ValidateSlice(options.instructions))
            return error.InvalidInstructions;
        _ = wire.encodedSize(msg.Message{ .system = .{ .content = options.instructions } }) catch return error.InvalidInstructions;
        var arena = Arena.init(gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        const requested: model.Binding = .{ .ref = options.model, .options = options.model_options, .source = options.source, .context_window = options.context_window, .max_output_tokens = options.max_output_tokens };
        const bound = try requested.clone(a);
        if (options.output_retention_days) |days| if (days == 0 or days > 36500) return error.InvalidLimits;
        if (options.output_directory) |dir| if (!options.durable or dir.len == 0 or dir.len > 4096 or !std.unicode.utf8ValidateSlice(dir) or std.mem.findScalar(u8, dir, 0) != null) return error.InvalidPath;
        if (options.disabled_tools.len > 1024) return error.InvalidTools;
        const disabled_names = try a.alloc([]const u8, options.disabled_tools.len);
        for (options.disabled_tools, disabled_names) |name, *dest| {
            if (name.len == 0 or name.len > 256 or !std.unicode.utf8ValidateSlice(name)) return error.InvalidTools;
            dest.* = try a.dupe(u8, name);
        }
        var env_arena = Arena.init(gpa);
        errdefer env_arena.deinit();
        var self: Thread = .{
            .disabled_tools = disabled_names,
            .attachment_arena = Arena.init(gpa),
            .request_arena = Arena.init(gpa),
            .output_retention_days = options.output_retention_days,
            .output_directory = if (options.output_directory) |dir| try a.dupe(u8, dir) else null,
            .gpa = gpa,
            .source = bound.source,
            .model_options = options.model_options,
            .inherited_options = options.model_options,
            .inherited_reserve = options.reserve_tokens,
            .inherited_keep = options.keep_recent_tokens,
            .images = options.images,
            .compaction_model = try cloneCompaction(a, options.compaction_model),
            .limits = .{ .context_window = options.context_window, .max_output_tokens = options.max_output_tokens, .reserve_tokens = options.reserve_tokens, .keep_recent_tokens = options.keep_recent_tokens },
            .retry_policy = options.retry_policy,
            .durable = options.durable,
            .env = if (options.env) |e| try e.clone(env_arena.allocator()) else null,
            .environment_arena = undefined,
            .catalog = .{},
            .hooks = options.hooks,
            .id = options.id,
            .model = bound.ref,
            .instructions = try a.dupe(u8, options.instructions),
        };
        self.catalog = try environment.catalogFor(&self, env_arena.allocator(), self.env, options.code_mode or options.external_tools.len != 0 or options.offline_namespaces.len != 0, options.external_tools);
        self.offline_namespaces = try environment.copyOffline(env_arena.allocator(), options.offline_namespaces, self.catalog.external);
        self.environment_arena = env_arena;
        if (self.catalog.code_prompt) |prompt_text| self.system.codemode = try a.dupe(u8, prompt_text);
        try self.owners.append(gpa, arena);
        return self;
    }

    /// Discover against the candidate environment, then send the matching
    /// discovered input. Removing an environment completes synchronously.
    pub fn replaceEnv(self: *Thread, next: ?Env) ![]const Output {
        if (self.status() != .idle or self.pump != null) return error.Busy;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const env = if (next) |e| try e.clone(arena.allocator()) else null;
        const catalog = try environment.catalogFor(self, arena.allocator(), env, self.catalog.code_prompt != null, self.catalog.external);
        var candidate: environment.Candidate = .{ .arena = arena, .env = env, .catalog = catalog, .ticket = undefined };
        if (env == null) {
            environment.install(self, &candidate, .{}) catch |err| {
                arena = candidate.arena;
                return err;
            };
            return &.{};
        }
        candidate.ticket = .{ .id = try self.sequence.take(ids.CallId) };
        self.candidate = candidate;
        self.outputs[0] = .{ .effect = .{ .discover = .{
            .ticket = candidate.ticket,
            .binding = catalog.binding.?,
            .query = .initial,
            .retained_paths = window.paths(self.context.items, env.?.fs.id, &self.retained_paths),
        } } };
        return self.outputs[0..1];
    }

    pub fn cancelEnvChange(self: *Thread, ticket: Ticket) void {
        const pending = if (self.candidate) |*c| c else return;
        if (!std.meta.eql(ticket, pending.ticket)) return;
        pending.arena.deinit();
        self.candidate = null;
    }

    pub fn deinit(self: *Thread) void {
        if (self.candidate) |*c| c.arena.deinit();
        self.environment_arena.deinit();
        if (self.lookup) |*query| query.arena.deinit();
        self.vm.reset(self.gpa);
        if (self.registry) |*owner| owner.deinit();
        self.attachment_arena.deinit();
        self.request_arena.deinit();
        self.archived.deinit(self.gpa);
        self.summary_stream.deinit(self.gpa);
        if (self.initial) |*initial| initial.arena.deinit();
        if (self.pending) |*pending| pending.deinit();
        if (self.active) |*active| active.response.deinit(self.gpa);
        for (self.owners.items) |*owner| owner.deinit();
        self.owners.deinit(self.gpa);
        self.entries.deinit(self.gpa);
        self.batch.deinit(self.gpa);
        self.progress.deinit(self.gpa);
        self.steering.deinit(self.gpa);
        self.context.deinit(self.gpa);
        self.* = undefined;
    }

    /// Atomically replace the host's ready external directory. Existing
    /// executions keep their own discovery snapshot. No host I/O runs here.
    pub fn replaceExternalTools(self: *Thread, defs: []const tools.ToolDefinition) !void {
        return self.replaceBindings(defs, &.{});
    }

    /// Missing tools are withdrawn unless their namespace is explicitly offline.
    /// Only previously declared script calls can wait. No placeholder is exposed.
    pub fn replaceBindings(self: *Thread, defs: []const tools.ToolDefinition, offline: []const []const u8) !void {
        if (self.catalog.code_prompt == null) return error.CodeModeDisabled;
        if (self.candidate != null or self.pending != null or self.loading != null or self.pump != null) return error.Busy;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var next: tools.Catalog = .{ .definitions = self.catalog.definitions[0 .. self.catalog.definitions.len - 1] };
        try @import("codemode/catalog.zig").enable(&next, arena.allocator(), try environment.externalFor(self, arena.allocator(), defs));
        next.binding = self.catalog.binding;
        const namespaces = try environment.copyOffline(arena.allocator(), offline, next.external);
        const filtered = try environment.filter(arena.allocator(), next, self.config);
        if (self.registry) |*owner| owner.deinit();
        self.registry = arena;
        self.offline_namespaces = namespaces;
        self.filtered = filtered;
        self.catalog.directory = next.directory;
        self.catalog.external = next.external;
        self.catalog.code_prompt = next.code_prompt;
    }

    pub fn isOffline(self: *const Thread, name: []const u8) bool {
        if (self.available().code_prompt == null or self.config.disabled(name)) return false;
        const dot = std.mem.findScalar(u8, name, '.') orelse return false;
        for (self.disabled_tools) |disabled| if (std.mem.eql(u8, disabled, name)) return false;
        for (self.offline_namespaces) |ns| if (std.mem.eql(u8, ns, name[0..dot])) return true;
        return false;
    }

    pub fn pendingBinding(self: *const Thread) ?@FieldType(event.Event, "binding_required") {
        const active = self.active orelse return null;
        const tool = active.tool orelse return null;
        const script = tool.script orelse return null;
        var missing: ?@FieldType(event.Event, "binding_required") = null;
        for (script.slots) |slot| {
            const f = slot.frame;
            if (!f.waitingBinding()) continue;
            if (!self.isOffline(f.name)) return .{ .ticket = f.ticket, .name = f.name };
            if (missing == null) missing = .{ .ticket = f.ticket, .name = f.name };
        }
        return missing;
    }

    pub fn status(self: *const Thread) ThreadStatus {
        if (self.lookup != null or self.pending != null or self.loading != null) return .waiting;
        if (self.candidate != null or self.preparation_ticket != null or self.initial != null) return .running;
        if (self.active) |active| {
            if (active.tool) |f| {
                if (f.stage == .before or f.stage == .after) return .waiting;
                if (f.script) |script| for (script.slots) |slot| {
                    if (slot.frame.waitingBinding() or slot.frame.stage == .before or slot.frame.stage == .after) return .waiting;
                };
            }
            if (active.reads) |reads| for (reads.slots) |slot| {
                if (slot == .open and (slot.open.stage == .before or slot.open.stage == .after)) return .waiting;
            };
        }
        return if (self.active != null or self.summary != null) .running else .idle;
    }

    pub fn currentTurn(self: *const Thread) ?ids.EntryId {
        return if (self.active) |a| a.turn else self.preparing;
    }

    pub fn history(self: *const Thread) []const Entry {
        return self.entries.items;
    }

    /// Begin a restore on a fresh durable instance. The driver must hold the
    /// writer lease before reading state or processing any returned action.
    pub fn restore(self: *Thread, timestamp: u64) ![]const Output {
        if (self.candidate != null or self.initial != null or !self.durable or self.position.revision != 0 or self.loading != null or self.pending != null) return error.Busy;
        self.loading = timestamp;
        self.outputs[0] = .{ .effect = .{ .load = .{ .id = self.id, .ticket = restore_ticket } } };
        return self.outputs[0..1];
    }

    /// Validate recovery against the original binding supplied to init. Apply
    /// the host's effective preference only to subsequent logical requests.
    pub fn restoreWithNext(self: *Thread, timestamp: u64, next: model.Binding) ![]const Output {
        return self.restoreWithModels(timestamp, next, self.compaction_model);
    }

    /// Initialize with the bindings of the frozen request. A new selection
    /// takes effect after validation, never midway through a summary.
    pub fn restoreWithModels(self: *Thread, timestamp: u64, next: model.Binding, compaction: ?model.Binding) ![]const Output {
        if (self.status() != .idle or self.position.revision != 0 or !self.durable) return error.Busy;
        const a = self.owners.items[0].allocator();
        self.after_restore = .{ .conversation = try next.clone(a), .compaction = try cloneCompaction(a, compaction) };
        return self.restore(timestamp);
    }

    fn bind(self: *Thread, next: model.Binding) void {
        self.model = next.ref;
        self.source = next.source;
        self.limits.context_window = next.context_window;
        self.limits.max_output_tokens = next.max_output_tokens;
        self.model_options = next.options;
        self.images = next.images;
    }

    fn applyPreferences(self: *Thread) void {
        self.model_options = self.config.options(self.inherited_options);
        self.limits.reserve_tokens = self.config.reserve_tokens orelse self.inherited_reserve;
        self.limits.keep_recent_tokens = self.config.keep_recent_tokens orelse self.inherited_keep;
    }

    const restore_ticket: Ticket = .{ .id = @fromBackingInt(1) };

    fn restoreInput(self: *Thread, input: Input) ![]const Output {
        const timestamp = self.loading.?;
        if (input != .loaded) return error.Busy;
        const loaded = input.loaded;
        if (!std.meta.eql(loaded.ticket, restore_ticket) or loaded.result != .snapshot) return &.{};
        var fresh = try Thread.init(self.gpa, .{
            .id = self.id,
            .model = self.model,
            .instructions = self.instructions,
            .durable = true,
            .source = self.source,
            .model_options = self.model_options,
            .images = self.images,
            .compaction_model = self.compaction_model,
            .context_window = self.limits.context_window,
            .max_output_tokens = self.limits.max_output_tokens,
            .reserve_tokens = self.limits.reserve_tokens,
            .keep_recent_tokens = self.limits.keep_recent_tokens,
            .retry_policy = self.retry_policy,
            .env = self.env,
            .hooks = self.hooks,
            .output_retention_days = self.output_retention_days,
            .output_directory = self.output_directory,
            .disabled_tools = self.disabled_tools,
            .code_mode = self.catalog.code_prompt != null,
            .external_tools = self.catalog.external,
            .offline_namespaces = self.offline_namespaces,
        });
        errdefer fresh.deinit();
        const active = try @import("thread/recovery.zig").load(&fresh, loaded.result.snapshot);
        if (self.after_restore) |next| {
            const a = fresh.owners.items[0].allocator();
            fresh.bind(try next.conversation.clone(a));
            fresh.inherited_options = next.conversation.options;
            fresh.compaction_model = try cloneCompaction(a, next.compaction);
        }
        fresh.applyPreferences();
        fresh.filtered = try environment.filter(fresh.owners.items[0].allocator(), fresh.catalog, fresh.config);
        const summarizing = fresh.summary != null;
        const preparing = fresh.preparing != null;
        if (summarizing) {
            // An unpublished standalone summary is abandoned on restart.
            var arena = Arena.init(self.gpa);
            errdefer arena.deinit();
            var seq = fresh.sequence;
            var change: changes.Change = .{ .timestamp = timestamp, .interrupted = true };
            var job = fresh.summary.?;
            const resume_job = job.reason != .standalone and !job.invalidated;
            if (job.retry_at == null) {
                change.entries = try arena.allocator().dupe(Entry, &.{try fresh.summaryUsage(&seq, timestamp, .interrupted, null)});
            }
            if (resume_job and job.retry_at != null) {
                fresh.outputs[0] = .{ .effect = .{ .timer = .{ .ticket = job.ticket, .due_ms = job.retry_at.? } } };
                arena.deinit();
            } else {
                if (resume_job and job.ticket.attempt <= job.retry_policy.max_retries) {
                    job.ticket = try job.ticket.retry();
                    job.binding = try job.binding.clone(arena.allocator());
                    change.summary = job;
                    change.preparation = .{ .turn = fresh.preparing.?, .steering = fresh.steering.items };
                } else {
                    change.summary_end = .failed;
                    try prepare.advance(&fresh, arena.allocator(), &seq, &change, if (job.reason == .overflow) .failed else .start);
                }
                _ = try fresh.submit(&arena, seq, change);
            }
        } else if (preparing) {
            _ = try fresh.continuePreparation(timestamp, .start);
        } else if (active) |ex| {
            fresh.active = .{ .preview_bytes = ex.preview_bytes, .config_revision = ex.config_revision, .model = ex.model, .source = ex.source, .turn = ex.turn, .ticket = ex.ticket, .retry_at = ex.retry_at, .policy = ex.retry_policy, .options = ex.options };
            fresh.loading = timestamp;
            if (ex.tool != null or ex.reads != null) {
                fresh.active.?.tool = ex.tool;
                fresh.active.?.reads = ex.reads;
                const bound = ex.binding != null and fresh.catalog.binding != null and std.mem.eql(u8, ex.binding.?, fresh.catalog.binding.?);
                _ = try fresh.toolStep(timestamp, .{ .recover = bound });
            } else if (!ex.cancelling and ex.retry_at != null) {
                fresh.outputs[0] = .{ .effect = .{ .timer = .{ .ticket = ex.ticket, .due_ms = ex.retry_at.? } } };
            } else if (ex.cancelling or ex.ticket.attempt > ex.retry_policy.max_retries) {
                _ = try fresh.finish(timestamp, if (ex.cancelling) .cancelled else .failed, null, null);
            } else {
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                var seq = fresh.sequence;
                const row = try fresh.attemptUsage(&seq, timestamp, .interrupted, null);
                _ = try fresh.submit(&arena, seq, .{
                    .timestamp = timestamp,
                    .entries = &.{row},
                    .next = try ex.ticket.retry(),
                    .resuming = true,
                });
            }
            fresh.loading = null;
        }
        self.deinit();
        self.* = fresh;
        return self.outputs[0..@intFromBool(active != null or summarizing or preparing)];
    }

    pub fn step(self: *Thread, input: Input) ![]const Output {
        if (self.catalog.code_prompt == null and self.pump == null and input != .configure and
            (self.pending == null or self.pending.?.change.config == null)) return self.stepOnce(input);
        if (self.pending == null and self.pump == null) _ = self.attachment_arena.reset(.free_all);
        // Reserve before accepting input. A committed script continuation may
        // immediately produce the next commit, without a host polling effect.
        try self.batch.ensureTotalCapacity(self.gpa, 384);
        if (self.pump == null) {
            const out = try self.stepOnce(input);
            if (self.pump == null) return out;
            self.batch.clearRetainingCapacity();
            self.batch.appendSliceAssumeCapacity(out);
        }
        while (self.pump) |timestamp| {
            self.pump = null;
            const out = self.toolStep(timestamp, if (self.revoking) .restrict else .run_script) catch |err| {
                self.vm.reset(self.gpa);
                self.pump = timestamp;
                return err;
            };
            self.revoking = false;
            if (out.len > self.batch.capacity - self.batch.items.len) return error.ScriptLimit;
            self.batch.appendSliceAssumeCapacity(out);
        }
        return self.batch.items;
    }

    fn stepOnce(self: *Thread, input: Input) ![]const Output {
        if (self.candidate) |*c| {
            if (input != .discovered) return error.Busy;
            const reply = input.discovered;
            if (!std.meta.eql(reply.ticket, c.ticket) or !projection.same(reply.binding, c.catalog.binding)) return &.{};
            errdefer self.cancelEnvChange(c.ticket);
            if (reply.result == .failed) return error.DiscoveryFailed;
            try environment.install(self, c, reply.result.found);
            self.candidate = null;
            return &.{};
        }
        if (self.pending != null) return self.storageInput(input);
        if (self.loading != null) return self.restoreInput(input);
        if (self.lookup) |*query| {
            if (input != .loaded) return error.Busy;
            const reply = input.loaded;
            if (!std.meta.eql(reply.ticket, query.ticket)) return &.{};
            if (reply.result == .failed) {
                query.arena.deinit();
                self.lookup = null;
                return self.reject(.{ .kind = .storage, .message = "Could not verify the prior request receipt." });
            }
            if (reply.result != .lookup) return &.{};
            const out = if (reply.result.lookup) |line| blk: {
                const row = try storage.codec.decodeLine(query.arena.allocator(), line);
                if (!projection.same(row.request_id, query.prompt.request_id) or row.data != .message or row.data.message != .user) return error.Corrupt;
                if (!input_data.sameContent(query.prompt.content, row.data.message.user.content)) break :blk self.reject(.{ .kind = .request_conflict, .message = "Request ID already belongs to different input." });
                break :blk self.one(.{ .input_accepted = .{ .entry = row.id, .turn = row.turn.? } });
            } else try self.prompt(query.prompt, null, true);
            query.arena.deinit();
            self.lookup = null;
            return out;
        }
        if (input == .configure) {
            if (self.initial != null or self.pump != null) return error.Busy;
            const selection = input.configure;
            var arena = Arena.init(self.gpa);
            errdefer arena.deinit();
            var config = try selection.apply(self.config);
            var binding = try (selection.binding orelse self.conversationBinding()).clone(arena.allocator());
            if (selection.binding != null) config.model = if (selection.inherit) null else binding.ref;
            const defaults = if (selection.binding) |target| target.options else self.inherited_options;
            binding.options = config.options(defaults);
            try config.ownDisabled(arena.allocator());
            const revoke = try dispatch.revocations(self, arena.allocator(), config);
            return self.submit(&arena, self.sequence, .{ .timestamp = selection.timestamp, .binding = binding, .inherited_options = defaults, .config = config, .revoke = revoke });
        }
        if (self.preparing) |turn| {
            switch (input) {
                .prompt => |p| return self.prompt(p, null, false),
                .cancel => |target| {
                    if (target.turn != turn) return &.{};
                    return self.continuePreparation(target.timestamp, .cancelled);
                },
                .discovered => |response| {
                    if (!self.matches(response, self.preparation_ticket orelse return &.{})) return &.{};
                    if (response.result == .failed) return self.continuePreparation(response.timestamp, .failed);
                    return self.continuePreparation(response.timestamp, .{ .discovered = response.result.found }) catch |err| switch (err) {
                        error.InvalidMaterials, error.MessageTooLarge => self.continuePreparation(response.timestamp, .failed),
                        else => return err,
                    };
                },
                else => if (self.summary == null) return &.{},
            }
        }
        if (self.summary != null) return self.summaryInput(input);
        if (self.initial) |*query| {
            if (input != .discovered) return error.Busy;
            const response = input.discovered;
            if (!self.matches(response, query.ticket)) return &.{};
            const out = if (response.result == .found)
                self.prompt(query.prompt, response.result.found, true) catch |err| switch (err) {
                    error.InvalidMaterials, error.MessageTooLarge => self.discoveryFailed(),
                    else => return err,
                }
            else
                self.discoveryFailed();
            query.arena.deinit();
            self.initial = null;
            return out;
        }
        const parent = if (self.active) |active| active.tool else null;
        const reads = if (self.active) |active| active.reads else null;
        const frame = switch (input) {
            inline .discovered, .tool_progress, .tool_result, .hook_resolved, .transformed, .resume_binding => |r| if (reads) |batch|
                batch.target(r.ticket)
            else if (parent) |f|
                @import("thread/script.zig").target(f, r.ticket)
            else
                null,
            else => parent,
        };
        switch (input) {
            .configure => unreachable,
            .resume_binding => |r| {
                const f = frame orelse return &.{};
                if (!f.waitingBinding() or !std.meta.eql(f.ticket, r.ticket) or self.isOffline(f.name)) return &.{};
                return self.toolStep(r.timestamp, .{ .rebind = r.ticket });
            },
            .compact => |c| return self.compact(c.timestamp, c.keep_recent_tokens),
            .cancel_compaction => return &.{},
            .discovered => |response| {
                const f = frame orelse return &.{};
                if (!self.matches(response, f.discovery orelse return &.{})) return &.{};
                return self.toolStep(response.timestamp, .{ .discovered = response });
            },
            .wake => |wake| {
                const active = self.active orelse return &.{};
                const due = active.retry_at orelse return &.{};
                if (!std.meta.eql(wake.ticket, active.ticket) or wake.timestamp < due) return &.{};
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                return self.submit(&arena, self.sequence, .{ .timestamp = wake.timestamp, .next = active.ticket, .resuming = true });
            },
            .tool_progress => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .running or f.cancelling or !std.meta.eql(f.ticket, r.ticket) or r.output.len > 50 * 1024 or !std.unicode.utf8ValidateSlice(r.output)) return &.{};
                try self.progress.ensureTotalCapacity(self.gpa, r.output.len);
                self.progress.clearRetainingCapacity();
                self.progress.appendSliceAssumeCapacity(r.output);
                return self.one(.{ .tool_update = .{ .ticket = r.ticket, .output = self.progress.items } });
            },
            .tool_result => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .running or !std.meta.eql(f.ticket, r.ticket)) return &.{};
                return self.toolStep(r.timestamp, .{ .result = r });
            },
            .hook_resolved => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .before or !std.meta.eql(f.ticket, r.ticket)) return &.{};
                return self.toolStep(r.timestamp, .{ .before = r });
            },
            .transformed => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .after or !std.meta.eql(f.ticket, r.ticket)) return &.{};
                return self.toolStep(r.timestamp, .{ .after = r });
            },
            .loaded, .committed, .commit_failed => return &.{},
            .prompt => |p| return self.prompt(p, null, false),
            .cancel => |target| {
                const active = self.active orelse return &.{};
                if (target.turn != active.turn) return &.{};
                if (frame != null or reads != null) {
                    if (active.cancelling()) return &.{};
                    return self.toolStep(target.timestamp, .cancel);
                }
                return self.finish(target.timestamp, .cancelled, null, null);
            },
            .model_event => |e| {
                if (frame != null or reads != null) return &.{};
                const active = self.active orelse return &.{};
                if (active.retry_at != null or !std.meta.eql(e.ticket, active.ticket)) return &.{};
                return self.receive(e) catch |err| switch (err) {
                    error.InvalidStream => self.failStream(e),
                    error.InvalidMessage, error.MessageTooLarge => self.finish(e.timestamp, .failed, null, null),
                    else => return err,
                };
            },
        }
    }

    /// Copy the latest confirmed conversation into a fresh destination.
    pub fn forkFrom(self: *Thread, parent: *const Thread, timestamp: u64) ![]const Output {
        if (self.id == parent.id or self.status() != .idle or parent.status() != .idle or self.position.revision != 0) return error.Busy;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var seq = parent.sequence;
        var imports: storage.outputs.Imports = .empty;
        var config = parent.config;
        config.revision = @intFromBool(!config.empty());
        if (config.model) |ref| config.model = try ref.clone(a);
        var rows: std.ArrayList(Entry) = .empty;
        var text: ?[]const u8 = null;
        for (parent.history(), 0..) |row, i| {
            if (row.data == .compaction) text = row.data.compaction.summary;
            if (!window.visible(parent.history(), i)) continue;
            var item = try window.clone(a, row);
            item.request_id = null;
            try storage.outputs.inherit(a, &imports, &item.data.message, parent.output_directory, self.output_directory, timestamp);
            try rows.append(a, item);
        }
        if (text) |summary| {
            text = try a.dupe(u8, summary);
            try rows.append(a, .{ .timestamp = timestamp, .id = try seq.take(ids.EntryId), .turn = null, .data = .{ .compaction = .{ .summary = text.?, .from = .{} } } });
        }
        if (rows.items.len == 0) return error.EmptyContext;
        return self.submit(&arena, seq, .{ .timestamp = timestamp, .entries = rows.items, .items = try window.project(a, rows.items, text), .fork = true, .imports = imports.keys(), .config = config, .code_store = try a.dupe(u8, parent.code_store) });
    }

    fn compact(self: *Thread, timestamp: u64, keep: u32) ![]const Output {
        if (self.summary != null) return &.{};
        if (self.active != null) {
            if (self.control.requested != null) return &.{};
            if (self.active.?.cancelling()) return &.{};
            var arena = Arena.init(self.gpa);
            errdefer arena.deinit();
            var control = self.control;
            control.requested = keep;
            return self.submit(&arena, self.sequence, .{ .timestamp = timestamp, .queue_compact = true, .control = control });
        }
        const count = try projection.cut(self.context.items, self.compaction != null, keep);
        var seq = self.sequence;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const binding = self.summaryBinding();
        const chunk_end = try schedule.chunkEnd(self.gpa, binding, self.context.items[0..count], 0, null) orelse return error.SummaryStepTooLarge;
        const job: storage.SummaryJob = .{ .end = chunk_end, .ticket = .{ .id = try seq.take(ids.CallId) }, .binding = binding, .from = try window.start(self, count), .count = std.math.cast(u32, count) orelse return error.HistoryLimit };
        return self.submit(&arena, seq, .{ .timestamp = timestamp, .summary = job });
    }

    fn summaryInput(self: *Thread, input: Input) ![]const Output {
        const job = self.summary.?;
        switch (input) {
            .compact => return &.{},
            .cancel_compaction => |target| return if (job.reason == .standalone and target.id == (job.first_id orelse job.ticket.id)) self.endSummary(target.timestamp, .cancelled, null) else &.{},
            .wake => |wake| {
                const due = job.retry_at orelse return &.{};
                if (!std.meta.eql(wake.ticket, job.ticket) or wake.timestamp < due) return &.{};
                if (job.invalidated) return self.endSummary(wake.timestamp, .failed, null);
                var next = job;
                next.retry_at = null;
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                return self.submit(&arena, self.sequence, .{
                    .timestamp = wake.timestamp,
                    .summary = next,
                    .preparation = if (self.preparing) |turn| .{ .turn = turn, .steering = self.steering.items } else null,
                });
            },
            .model_event => |event_| {
                if (job.retry_at != null or !std.meta.eql(event_.ticket, job.ticket)) return &.{};
                switch (event_.data) {
                    .began => |part| self.summary_stream.begin(self.gpa, part, null) catch |err| switch (err) {
                        error.InvalidStream => return self.endSummary(event_.timestamp, .failed, null),
                        else => return err,
                    },
                    inline .delta, .ended => |part| {
                        _ = self.summary_stream.append(self.gpa, part.index, part.block, part.part, if (event_.data == .delta) event_.data.delta.text else event_.data.ended.snapshot, event_.data == .ended) catch |err| switch (err) {
                            error.InvalidStream => return self.endSummary(event_.timestamp, .failed, null),
                            else => return err,
                        };
                    },
                    .finished => |response| return self.endSummary(event_.timestamp, if (response.status == .completed and response.failure == null and !response.refused and !self.summary_stream.refused) .completed else .failed, response),
                }
            },
            .prompt => |p| return self.prompt(p, null, false),
            else => {},
        }
        return &.{};
    }

    fn continuePreparation(self: *Thread, timestamp: u64, action: prepare.Action) ![]const Output {
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var seq = self.sequence;
        var change: changes.Change = .{ .timestamp = timestamp };
        if (action == .cancelled and self.summary != null) {
            change.summary_end = .cancelled;
            if (self.summary.?.retry_at == null)
                change.entries = try arena.allocator().dupe(Entry, &.{try self.summaryUsage(&seq, timestamp, .cancelled, null)});
        }
        try prepare.advance(self, arena.allocator(), &seq, &change, action);
        return self.submit(&arena, seq, change);
    }

    fn summaryUsage(self: *Thread, seq: *ids.IdSequence, timestamp: u64, status_: storage.AttemptStatus, response: ?stream.Finished) !Entry {
        return .{ .id = try seq.take(ids.EntryId), .turn = if (self.summary.?.reason == .standalone) null else self.preparing, .timestamp = timestamp, .data = .{ .usage = .{
            .ticket = self.summary.?.ticket,
            .model = self.summary.?.binding.ref,
            .usage = if (response) |r| r.usage orelse .{} else .{},
            .summary = true,
            .status = status_,
        } } };
    }

    fn endSummary(self: *Thread, timestamp: u64, status_: storage.TurnStatus, response: ?stream.Finished) ![]const Output {
        const job = self.summary.?;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var seq = self.sequence;
        var rows: std.ArrayList(Entry) = .empty;
        if (!job.invalidated and response != null) {
            if (response.?.failure) |failure| {
                if (job.retry_policy.delay(job.ticket.attempt, failure)) |delay| {
                    var next = job;
                    next.ticket = try job.ticket.retry();
                    next.retry_at = try std.math.add(u64, timestamp, delay);
                    const usage = try self.summaryUsage(&seq, timestamp, .failed, response);
                    return self.submit(&arena, seq, .{
                        .timestamp = timestamp,
                        .entries = &.{usage},
                        .summary = next,
                        .preparation = if (self.preparing) |turn| .{ .turn = turn, .steering = self.steering.items } else null,
                    });
                }
            }
        }
        var text = if (status_ == .completed and !job.invalidated) blk: {
            const content = self.summary_stream.finish(a, response.?.content, &seq, false) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => break :blk null,
            };
            break :blk window.text(a, content) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => null,
            };
        } else null;
        const overflowed = !job.invalidated and response != null and response.?.failure != null and response.?.failure.?.kind == .context_overflow;
        const next_end = if (overflowed)
            schedule.smallerChunk(self.context.items, job)
        else if (text != null and job.end < job.count)
            try schedule.chunkEnd(self.gpa, job.binding, self.context.items[0..job.count], job.end, text)
        else
            null;
        if (next_end) |end| {
            const usage = try self.summaryUsage(&seq, timestamp, if (overflowed) .failed else .completed, response);
            var next = job;
            if (!overflowed) {
                next.start = job.end;
                next.previous = text;
            }
            next.end = end;
            next.first_id = job.first_id orelse job.ticket.id;
            next.ticket = .{ .id = try seq.take(ids.CallId) };
            return self.submit(&arena, seq, .{
                .timestamp = timestamp,
                .entries = &.{usage},
                .summary = next,
                .preparation = if (self.preparing) |turn| .{ .turn = turn, .steering = self.steering.items } else null,
            });
        }
        if (job.end < job.count) text = null;
        const status_final = if (status_ == .completed and text == null) storage.TurnStatus.failed else status_;
        const attempt_status: storage.AttemptStatus = switch (status_final) {
            .completed => .completed,
            .failed => .failed,
            .cancelled => .cancelled,
        };
        if (job.retry_at == null) try rows.append(a, try self.summaryUsage(&seq, timestamp, attempt_status, response));
        var change: changes.Change = .{ .timestamp = timestamp, .summary_end = status_final };
        if (text) |summary| {
            rows.items[0].data.usage.model = try job.binding.ref.clone(a);
            try rows.append(a, .{ .timestamp = timestamp, .turn = null, .id = try seq.take(ids.EntryId), .data = .{ .compaction = .{ .summary = summary, .from = job.from } } });
            if (!self.durable) {
                change.receipts = try window.receipts(a, self.gpa, self.history(), job.from);
                try self.archived.ensureUnusedCapacity(self.gpa, change.receipts.len);
            }
            change.window = try window.retained(self, a, job.from);
            change.items = try window.project(a, change.window.?, summary);
        }
        change.entries = rows.items;
        try schedule.feedback(self, job, &change);
        try prepare.advance(self, a, &seq, &change, if (job.reason == .overflow and text == null) .failed else .start);
        return self.submit(&arena, seq, change);
    }

    fn toolStep(self: *Thread, timestamp: u64, action: dispatch.Action) ![]const Output {
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var seq = self.sequence;
        const change = try dispatch.prepare(self, arena.allocator(), &seq, timestamp, action);
        return self.submit(&arena, seq, change);
    }

    fn failStream(self: *Thread, e: stream.ModelEvent) ![]const Output {
        const usage = if (e.data == .finished) e.data.finished.usage else null;
        return self.finish(e.timestamp, .failed, null, usage) catch |err| switch (err) {
            error.InvalidMessage => self.finish(e.timestamp, .failed, null, null),
            else => return err,
        };
    }

    fn one(self: *Thread, value: event.Event) []const Output {
        self.outputs[0] = .{ .event = value };
        return self.outputs[0..1];
    }

    fn reject(self: *Thread, failure: event.InputError) []const Output {
        return self.one(.{ .input_rejected = failure });
    }

    fn duplicate(self: *Thread, p: Prompt, key: ids.RequestId) ?[]const Output {
        for ([_][]const Entry{ self.steering.items, self.entries.items }) |list| {
            for (list) |entry| {
                const existing = entry.request_id orelse continue;
                if (!std.mem.eql(u8, existing, key)) continue;
                if (!input_data.sameContent(p.content, entry.data.message.user.content))
                    return self.reject(.{ .kind = .request_conflict, .message = "Request ID already belongs to different input." });
                return self.one(.{ .input_accepted = .{ .entry = entry.id, .turn = entry.turn.? } });
            }
        }
        return null;
    }

    fn matches(self: *Thread, response: discovery.Discovery, ticket: Ticket) bool {
        return std.meta.eql(response.ticket, ticket) and std.mem.eql(u8, response.binding, self.catalog.binding orelse return false);
    }

    fn initialQuery(self: *Thread, ticket: Ticket) discovery.Request {
        return .{ .ticket = ticket, .binding = self.catalog.binding.?, .query = .initial, .retained_paths = window.paths(self.context.items, self.env.?.fs.id, &self.retained_paths) };
    }

    fn discoveryFailed(self: *Thread) []const Output {
        return self.reject(.{ .kind = .discovery, .message = "Could not load project instructions." });
    }

    fn prompt(self: *Thread, p: Prompt, found: ?discovery.Materials, checked: bool) ![]const Output {
        if (self.active) |active| if (active.cancelling()) return self.reject(.{ .kind = .cancelling, .message = "Turn is being cancelled." });
        const invalid: event.InputError = .{ .kind = .invalid_input, .message = "Invalid prompt." };
        const large: event.InputError = .{ .kind = .input_too_large, .message = "Prompt exceeds the input limit." };
        if (p.content.len == 0) return self.reject(invalid);
        if (p.content.len > 1024) return self.reject(large);
        if (p.request_id) |key| {
            if (key.len > max_key_bytes) return self.reject(large);
            if (key.len == 0 or !std.unicode.utf8ValidateSlice(key)) return self.reject(invalid);
            if (self.duplicate(p, key)) |output| return output;
        }
        if (self.steering.items.len >= max_steering) return self.reject(large);
        // Reserve room for queued guidance and a terminal response.
        if (self.durable and (self.history_bytes > storage.codec.max_history - storage.codec.max_segment or
            self.entries.items.len > storage.codec.max_rows - max_steering - 4)) return self.reject(large);

        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        const owned = input_data.copyContent(a, p.content) catch |err| switch (err) {
            error.InvalidInput, error.InputTooLarge => {
                arena.deinit();
                return self.reject(if (err == error.InvalidInput) invalid else large);
            },
            else => return err,
        };
        var seq = self.sequence;
        const id = try seq.take(ids.EntryId);
        const turn = self.currentTurn() orelse id;
        const user: Entry = .{
            .id = id,
            .timestamp = p.timestamp,
            .turn = turn,
            .request_id = if (p.request_id) |key| try a.dupe(u8, key) else null,
            .data = .{ .message = .{ .user = .{ .content = owned } } },
        };
        const size = wire.encodedSize(user.data.message) catch |err| {
            arena.deinit();
            return self.reject(if (err == error.MessageTooLarge) large else invalid);
        };

        if (!checked and user.request_id != null) {
            const key = user.request_id.?;
            if (self.durable and !std.meta.eql(self.window_start, storage.Location{})) {
                const ticket: Ticket = .{ .id = try self.sequence.take(ids.CallId) };
                self.lookup = .{ .arena = arena, .ticket = ticket, .prompt = .{ .content = owned, .timestamp = p.timestamp, .request_id = key } };
                self.outputs[0] = .{ .effect = .{ .load = .{ .ticket = ticket, .id = self.id, .lookup = .{ .key = key, .before = self.window_start, .position = self.position } } } };
                return self.outputs[0..1];
            }
            const digest = window.Receipt.hash(key);
            for (self.archived.items) |receipt| {
                if (!std.meta.eql(receipt.key, digest)) continue;
                const content = window.Receipt.hash(try user.data.message.encode(a));
                arena.deinit();
                if (!std.meta.eql(receipt.content, content)) return self.reject(.{ .kind = .request_conflict, .message = "Request ID already belongs to different input." });
                return self.one(.{ .input_accepted = .{ .entry = receipt.entry, .turn = receipt.turn } });
            }
        }
        if (self.currentTurn() != null) {
            if (size > max_steering_bytes - self.steering_bytes) {
                arena.deinit();
                return self.reject(large);
            }
            try self.steering.ensureUnusedCapacity(self.gpa, 1);
            return self.submit(&arena, seq, .{ .timestamp = p.timestamp, .steer = user, .steer_size = size });
        }

        if (self.summary != null) {
            return self.submit(&arena, seq, .{ .timestamp = p.timestamp, .entries = &.{user}, .items = &.{user.data.message}, .begin_turn = true, .preparation = .{ .turn = user.id } });
        }
        if (self.env != null and self.refresh and found == null) {
            const query: Ticket = .{ .id = try self.sequence.take(ids.CallId) };
            self.initial = .{ .arena = arena, .ticket = query, .prompt = .{ .content = owned, .timestamp = p.timestamp, .request_id = user.request_id } };
            self.outputs[0] = .{ .effect = .{ .discover = self.initialQuery(query) } };
            return self.outputs[0..1];
        }

        const system = if (found) |data| try projection.System.initial(a, self.env.?, self.available(), data) else if (self.ready_system) |ready| try environment.copySystem(a, ready) else if (self.refresh and self.env == null) projection.System{ .codemode = self.available().code_prompt } else self.system;
        var entries: [2]Entry = undefined;
        entries[0] = user;
        const first = !self.baseline;
        const declaration = try environment.declaration(self, a, system, first);
        if (declaration) |message| entries[1] = .{
            .id = try seq.take(ids.EntryId),
            .timestamp = p.timestamp,
            .turn = null,
            .data = .{ .message = message },
        };
        const ticket: Ticket = .{ .id = try seq.take(ids.CallId) };
        return self.submit(&arena, seq, .{
            .timestamp = p.timestamp,
            .system = if (first or self.refresh or self.ready_system != null or declaration != null) system else null,
            .entries = entries[0..if (declaration != null) @as(usize, 2) else 1],
            .items = &.{user.data.message},
            .next = ticket,
        }) catch |err| switch (err) {
            error.ContextOverflow => {
                arena.deinit();
                return self.reject(.{ .kind = .input_too_large, .message = "Required input exceeds the model context window." });
            },
            else => return err,
        };
    }

    /// Prepare capacity and candidate bytes before exposing any dependent event.
    fn submit(self: *Thread, owner: *Arena, sequence: ids.IdSequence, proposed: changes.Change) ![]const Output {
        var change = proposed;
        var seq = sequence;
        // Safe reads may run before publication. The next durable boundary
        // (including steering or a config change) also publishes their origin.
        if (self.durable and change.provisional) {
            try self.owners.append(self.gpa, owner.*);
            self.sequence = seq;
            if (change.entries.len != 0) self.active.?.provisional = change.entries[0];
            var n: usize = 0;
            for (change.notices) |notice| {
                self.outputs[n] = .{ .event = notice };
                n += 1;
            }
            return self.applyReads(change, n);
        }
        if (self.active) |active| if (active.provisional) |row| {
            const a = owner.allocator();
            change.entries = try std.mem.concat(a, Entry, &.{ &.{row}, change.entries });
            change.items = try std.mem.concat(a, msg.Message, &.{ &.{row.data.message}, change.items });
        };
        if (change.next != null and !change.resuming) {
            try @import("thread/prepare.zig").refreshDirectory(self, owner.allocator(), &seq, &change);
        }
        if (change.window != null) {
            // The old window may own the latest model selection.
            const a = owner.allocator();
            change.binding = try self.conversationBinding().clone(a);
            change.config = self.config;
            if (self.config.model) |ref| change.config.?.model = try ref.clone(a);
        }
        if (change.config) |*config| {
            if (change.window != null or change.fork) try config.ownDisabled(owner.allocator());
            change.filtered = try environment.filter(owner.allocator(), self.catalog, config.*);
        }
        if (change.window != null and change.code_store == null) change.code_store = try owner.allocator().dupe(u8, self.code_store);
        if (change.system) |*system| {
            if (system.rendered == null or !projection.same(system.instructions, self.system.instructions)) try system.render(owner.allocator(), self.instructions);
        }
        if (change.next != null or (change.end != null and self.control.requested != null)) {
            var preview = Arena.init(self.gpa);
            defer preview.deinit();
            if (change.next != null) {
                _ = self.request_arena.reset(.free_all);
                if (change.resuming) try schedule.replay(self, &change);
                try continuation.prepare(self, &change);
            }
            const check = if (self.preparing != null) schedule.verifyContinuation(self, preview.allocator(), &change) else schedule.plan(self, preview.allocator(), &seq, &change);
            check catch |err| switch (err) {
                error.ContextOverflow => {
                    if (self.currentTurn() == null) return err;
                    try schedule.failTurn(self, owner.allocator(), &seq, &change);
                },
                else => return err,
            };
        }
        if (change.summary) |*job| {
            if (self.summary == null) {
                job.retry_policy = self.retry_policy;
                job.config_revision = self.config.revision;
            }
            if (job.retry_at == null) change.chunk_items = try schedule.chunkItems(self, owner.allocator(), job.*, change.items);
        }
        try self.entries.ensureUnusedCapacity(self.gpa, change.entries.len);
        try self.context.ensureUnusedCapacity(self.gpa, change.items.len);
        try self.owners.ensureUnusedCapacity(self.gpa, 1);
        var base = self.position;
        var scratch = Arena.init(self.gpa);
        defer if (!self.durable) scratch.deinit();
        errdefer if (self.durable) scratch.deinit();
        const a = scratch.allocator();
        var intent: ?storage.Commit = null;
        if (change.cancel != null) {
            base = try base.advance(&.{});
            if (self.durable) {
                const ticket = Ticket{ .id = try seq.take(ids.CallId) };
                var execution = self.activeSnapshot();
                execution.cancelling = true;
                intent = try changes.encode(a, self.position, .{
                    .id = self.id,
                    .config = self.config,
                    .position = base,
                    .next_id = seq.next,
                    .updated_at = change.timestamp,
                    .usage = self.usage,
                    .code_store = storage.Blob.of(self.code_store),
                    .compaction = self.compaction,
                    .execution = execution,
                }, ticket, &.{});
            }
        }
        var state: storage.State = .{
            .config = change.config orelse self.config,
            .code_store = storage.Blob.of(change.code_store orelse self.code_store),
            .id = self.id,
            .position = try base.advance(change.entries),
            .updated_at = change.timestamp,
            .next_id = seq.next,
            .usage = if (change.fork) .{} else try changes.accumulate(self.usage, change.entries),
            .compaction = self.compaction,
            .summary = change.summary orelse if (change.preparation != null and change.summary_end == null) self.summary else null,
            .preparation = change.preparation,
            .control = change.control orelse self.control,
            .execution = null,
        };
        var fork: ?changes.Fork = null;
        if (change.fork and self.durable) {
            const rows = try owner.allocator().dupe(Entry, change.entries);
            fork = try changes.partition(a, self.id, &seq, rows, change.imports);
            change.entries = rows;
            state.position = fork.?.position;
            if (rows[rows.len - 1].data == .compaction) state.compaction = rows[rows.len - 1].location;
        } else if (change.entries.len != 0) {
            const rows = try owner.allocator().dupe(Entry, change.entries);
            var offset: u64 = if (state.position.segment == base.segment) base.offset else 0;
            for (rows) |*row| {
                row.location = .{ .segment = state.position.segment, .offset = offset };
                if (row.data == .compaction) state.compaction = row.location;
                offset += try row.lineSize();
            }
            change.entries = rows;
        }
        change.public_entries = try continuation.publicEntries(owner.allocator(), change.entries);
        if (change.config != null and change.window == null) {
            state.summary = self.summary;
            if (state.summary) |*job| {
                if (self.compaction_model == null and change.binding != null) {
                    const old = job.binding;
                    const new = change.binding.?;
                    if (!projection.same(old.ref.provider, new.ref.provider) or !projection.same(old.ref.id, new.ref.id) or
                        !projection.same(old.source, new.source) or old.images != new.images or
                        old.context_window != new.context_window or old.max_output_tokens != new.max_output_tokens or !std.meta.eql(old.options, new.options)) job.invalidated = true;
                }
            }
            if (self.active != null) state.execution = self.activeSnapshot();
            if (self.preparing) |turn| state.preparation = .{ .turn = turn, .steering = self.steering.items };
        }
        if (!self.durable) {
            const start = self.apply(owner.*, state, change);
            if (change.cancel) |ticket| {
                std.mem.copyBackwards(Output, self.outputs[2..][0..start.len], start);
                self.outputs[0] = .{ .event = .{ .committed = .{ .position = base, .entries = &.{} } } };
                self.outputs[1] = .{ .effect = .{ .cancel = ticket } };
                return self.outputs[0 .. start.len + 2];
            }
            return start;
        }

        const store_ticket: Ticket = .{ .id = try seq.take(ids.CallId) };
        state.next_id = seq.next;
        if (change.queue_compact) {
            state.execution = self.activeSnapshot();
        } else if (change.steer) |user| {
            const pending = try a.alloc(Entry, self.steering.items.len + 1);
            @memcpy(pending[0..self.steering.items.len], self.steering.items);
            pending[pending.len - 1] = user;
            if (self.preparing) |turn| {
                state.summary = self.summary;
                state.preparation = .{ .turn = turn, .steering = pending };
            } else {
                var execution = self.activeSnapshot();
                execution.steering = pending;
                state.execution = execution;
            }
        } else if (change.reads) |batch| {
            var ex = self.activeSnapshot();
            if (change.entries.len != 0) ex.cutoff = change.entries[change.entries.len - 1].id;
            ex.reads = batch;
            ex.cancelling = batch.cancelling;
            state.execution = ex;
        } else if (change.tool) |f| {
            var ex = self.activeSnapshot();
            if (change.entries.len != 0) ex.cutoff = change.entries[change.entries.len - 1].id;
            ex.tool = f;
            ex.cancelling = f.cancelling;
            state.execution = ex;
        } else if (change.next) |ticket| {
            const cutoff = if (change.resuming) self.requestCutoff() else prepare.cutoff(change.entries) orelse self.requestCutoff();
            state.execution = .{
                .preview_bytes = change.preview_bytes,
                .ticket = ticket,
                .turn = self.currentTurn() orelse change.entries[0].id,
                .binding = self.catalog.binding,
                .cutoff = cutoff,
                .config_revision = if (change.resuming) self.active.?.config_revision else self.config.revision,
                .retry_policy = if (change.resuming) self.active.?.policy else self.retry_policy,
                .options = if (change.resuming) self.active.?.options else self.model_options,
                .source = if (change.resuming) self.active.?.source else self.source,
                .retry_at = change.retry_at,
                .model = if (change.resuming) self.active.?.model else self.model,
                .steering = if (change.resuming) self.steering.items else &.{},
            };
        }

        var log: ?storage.Append = null;
        if (state.execution) |*ex| if (ex.tool) |*tool| if (tool.script != null) {
            if (change.tool != null) {
                log = try @import("codemode/log.zig").append(a, tool, self.active.?.tool, self.catalog.binding.?, state.code_store);
                change.tool = tool.*;
            }
            tool.script.?.directory = null;
            tool.script.?.deliveries = &.{};
        };
        var saved = change;

        saved.items = try a.dupe(msg.Message, change.items);
        saved.notices = try a.dupe(event.Event, change.notices);
        var candidate = try changes.encode(a, base, state, store_ticket, if (fork) |f| f.tail else change.entries);
        if (fork) |f| candidate.fork_prefix = f.prefix;
        candidate.execution_log = log;
        candidate.imports = change.imports;
        candidate.attachments = change.attachments;
        if (change.code_store) |bytes| if (state.code_store != null and !std.mem.eql(u8, bytes, self.code_store)) {
            candidate.code_store = bytes;
        };
        if (candidate.history.len > storage.codec.max_history - self.history_bytes or
            change.entries.len > storage.codec.max_rows - self.entries.items.len) return error.HistoryLimit;
        self.pending = .{ .payload = owner.*, .scratch = scratch, .change = saved, .state = state, .commit = candidate, .stages = if (fork) |f| f.stages else &.{}, .intent = intent };
        return self.sendCommit();
    }

    fn requestCutoff(self: *const Thread) ids.EntryId {
        return prepare.cutoff(self.entries.items).?;
    }

    fn activeSnapshot(self: *const Thread) storage.Execution {
        const active = self.active.?;
        return .{ .preview_bytes = active.preview_bytes, .config_revision = active.config_revision, .ticket = active.ticket, .turn = active.turn, .model = active.model, .binding = self.catalog.binding, .tool = active.tool, .reads = active.reads, .cancelling = active.cancelling(), .cutoff = if (active.provisional) |row| row.id else self.requestCutoff(), .source = active.source, .options = active.options, .retry_policy = active.policy, .retry_at = active.retry_at, .steering = self.steering.items };
    }

    fn retryCommit(self: *Thread) ![]const Output {
        const pending = &self.pending.?;
        const c = if (pending.stages.len != 0) &pending.stages[0] else if (pending.intent) |*intent| intent else &pending.commit;
        c.ticket = try c.ticket.retry();
        pending.verifying = false;
        return self.sendCommit();
    }

    fn sendCommit(self: *Thread) []const Output {
        self.outputs[0] = .{ .effect = .{ .commit = self.pending.?.current() } };
        return self.outputs[0..1];
    }

    fn confirm(self: *Thread, receipt: storage.Receipt) []const Output {
        const pending = &self.pending.?;
        const candidate = pending.current();
        if (!std.meta.eql(candidate.receipt(), receipt)) return &.{};
        pending.verifying = false;
        if (pending.stages.len != 0) {
            pending.stages = pending.stages[1..];
            return self.sendCommit();
        }
        for (candidate.fork_prefix) |part| self.history_bytes += part.size;
        if (pending.intent != null) {
            self.position = candidate.position;
            pending.intent = null;
            self.outputs[0] = .{ .event = .{ .committed = .{ .position = candidate.position, .entries = &.{} } } };
            self.outputs[1] = .{ .effect = .{ .cancel = pending.change.cancel.? } };
            self.outputs[2] = .{ .effect = .{ .commit = pending.commit } };
            return self.outputs[0..3];
        }
        const result = self.apply(pending.payload, pending.state, pending.change);
        pending.scratch.deinit();
        self.pending = null;
        return result;
    }

    fn storageInput(self: *Thread, input: Input) ![]const Output {
        const pending = &self.pending.?;
        const candidate = pending.current();
        switch (input) {
            .committed => |receipt| return if (pending.verifying) &.{} else self.confirm(receipt),
            .commit_failed => |failure| {
                if (pending.verifying or !std.meta.eql(failure.ticket, candidate.ticket)) return &.{};
                if (failure.kind == .output_unavailable) {
                    try changes.dropTranscript(self, pending);
                    return self.sendCommit();
                }
                if (failure.kind == .unpublished) {
                    if (failure.retry) return self.retryCommit();
                    if (!pending.change.begin_turn and pending.change.steer == null and (self.summary != null or self.currentTurn() != null or pending.change.summary != null or pending.change.fork)) return error.StorageUnavailable;
                    // A delayed acknowledgement must never match a new prompt.
                    self.sequence.next = pending.state.next_id;
                    pending.deinit();
                    self.pending = null;
                    return self.reject(.{ .kind = .storage, .message = "Prompt was not published." });
                }
                pending.verifying = true;
                self.outputs[0] = .{ .effect = .{ .load = .{ .ticket = candidate.ticket, .id = self.id, .verify = candidate } } };
                return self.outputs[0..1];
            },
            .loaded => |loaded| {
                if (!pending.verifying or !std.meta.eql(loaded.ticket, candidate.ticket)) return &.{};
                switch (loaded.result) {
                    .verified => |receipt| return self.confirm(receipt),
                    .unpublished => return self.retryCommit(),
                    .snapshot, .lookup, .failed => return &.{},
                }
            },
            else => return error.Busy,
        }
    }

    fn applyReads(self: *Thread, change: changes.Change, start: usize) []const Output {
        self.active.?.response.deinit(self.gpa);
        self.active.?.reads = change.reads;
        return self.launchFrames(change.launch, start, null);
    }

    fn launchFrames(self: *Thread, frames: []const tools.Frame, start: usize, parent: ?ids.CallId) []const Output {
        var i = start;
        for (frames, 0..) |child, n| {
            if (child.cancelling) {
                self.outputs[i] = .{ .effect = .{ .cancel = child.ticket } };
            } else if (child.discovery) |ticket| {
                self.child_paths[n][0] = child.arguments.object.get("path").?.string;
                self.outputs[i] = .{ .effect = .{ .discover = .{ .ticket = ticket, .binding = self.catalog.binding.?, .query = .{ .paths = &self.child_paths[n] } } } };
            } else if (child.waitingBinding()) {
                self.outputs[i] = .{ .event = .{ .binding_required = .{ .name = child.name, .ticket = child.ticket } } };
            } else if (child.stage == .running) {
                self.outputs[i] = .{ .event = .{ .tool_start = child.ticket } };
                i += 1;
                self.outputs[i] = .{ .effect = .{ .tool = child.invocation() } };
            } else self.outputs[i] = .{ .effect = .{ .hook = child.hook(parent) } };
            i += 1;
        }
        return self.outputs[0..i];
    }

    fn apply(self: *Thread, payload: Arena, state: storage.State, change: changes.Change) []const Output {
        if (self.active) |*active| active.provisional = null;
        self.config = state.config;
        if (change.binding) |binding| self.bind(binding);
        if (change.inherited_options) |options| self.inherited_options = options;
        if (change.config != null) {
            self.applyPreferences();
            self.filtered = change.filtered;
            if (change.revoke.len != 0) {
                self.revoking = true;
                self.pump = change.timestamp;
            }
        }
        if (change.config != null and change.window == null) self.summary = state.summary;
        if (self.vm.machine) |m| {
            if (change.end != null or change.next != null or (change.tool != null and (change.tool.?.script == null or change.tool.?.ticket.id != m.parent or change.tool.?.cancelling or change.tool.?.script.?.stopping))) self.vm.reset(self.gpa);
        }
        if (change.window) |retained| {
            self.archived.appendSliceAssumeCapacity(change.receipts);
            self.window_start = self.summary.?.from;
            for (self.owners.items[1..]) |*owner| owner.deinit();
            self.owners.items.len = 1;
            self.entries.clearRetainingCapacity();
            self.entries.appendSliceAssumeCapacity(retained);
            self.context.clearRetainingCapacity();
            self.system = .{};
            self.declared = .{};
            self.baseline = false;
            self.refresh = true;
            self.history_bytes = 0;
            for (retained) |row| self.history_bytes += @intCast(row.lineSize() catch unreachable);
        }
        self.control = if (change.end != null) .{} else state.control;
        if (change.code_store) |bytes| self.code_store = bytes;
        self.compaction = state.compaction;
        self.owners.appendAssumeCapacity(payload);
        self.entries.appendSliceAssumeCapacity(change.entries);
        self.context.appendSliceAssumeCapacity(change.items);
        if (change.system) |system| {
            self.system = system;
            self.ready_system = null;
            for (change.entries) |row| {
                if (row.data == .message and row.data.message == .system) self.declared.apply(row.data.message.system);
            }
            self.baseline = true;
            self.refresh = false;
        }
        self.sequence.next = state.next_id;
        self.usage = state.usage;
        if (self.durable) {
            const prior = if (self.position.segment == state.position.segment) self.position.offset else 0;
            self.history_bytes += @intCast(state.position.offset - prior);
        }
        self.position = state.position;
        var i: usize = 0;
        for (change.notices) |notice| {
            self.outputs[i] = .{ .event = notice };
            i += 1;
        }
        self.outputs[i] = .{ .event = .{ .committed = .{ .position = state.position, .entries = change.public_entries, .attachments = change.attachments } } };
        i += 1;
        for (change.revoke) |ticket| {
            self.outputs[i] = .{ .effect = .{ .cancel = ticket } };
            i += 1;
        }
        if (change.reads != null) return self.applyReads(change, i);
        if (change.fork or change.queue_compact or (change.config != null and change.window == null)) return self.outputs[0..i];
        if (self.summary) |prior| {
            if (!change.interrupted and prior.ticket.attempt > 1 and (change.summary_end != null or
                (change.summary != null and prior.retry_at == null)))
            {
                self.outputs[i] = .{ .event = .{ .retry_end = prior.ticket } };
                i += 1;
            }
        }
        if (change.summary) |job| {
            if (self.active) |*active| {
                active.response.deinit(self.gpa);
                self.active = null;
            }
            if (change.end) |end| {
                self.outputs[i] = .{ .event = .{ .turn_end = end } };
                i += 1;
            }
            if (change.preparation) |prep| {
                self.preparing = prep.turn;
                if (change.begin_turn) {
                    self.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = prep.turn, .turn = prep.turn } } };
                    self.outputs[i + 1] = .{ .event = .{ .turn_start = prep.turn } };
                    i += 2;
                }
            }
            self.summary_stream.deinit(self.gpa);
            self.summary = job;
            if (job.retry_at) |due| {
                self.outputs[i] = .{ .event = .{ .retry_start = .{ .ticket = job.ticket, .due_ms = due } } };
                self.outputs[i + 1] = .{ .effect = .{ .timer = .{ .ticket = job.ticket, .due_ms = due } } };
                return self.outputs[0 .. i + 2];
            }
            if (!change.interrupted and job.first_id == null and job.ticket.attempt == 1) {
                self.outputs[i] = .{ .event = .{ .compaction_start = job.ticket } };
                i += 1;
            }
            self.outputs[i] = .{ .effect = .{ .model = .{
                .purpose = .summary,
                .config_revision = job.config_revision,
                .ticket = job.ticket,
                .model = job.binding.ref,
                .source = job.binding.source,
                .options = job.binding.options,
                .instructions = @embedFile("thread/summary.txt"),
                .items = change.chunk_items,
                .cutoff = window.lastSelected(self, job.end),
            } } };
            return self.outputs[0 .. i + 1];
        }
        if (change.summary_end) |result| {
            if (result == .cancelled) {
                self.outputs[i] = .{ .effect = .{ .cancel = self.summary.?.ticket } };
                i += 1;
            }
            self.summary = null;
            self.summary_stream.deinit(self.gpa);
            if (!change.interrupted) {
                self.outputs[i] = .{ .event = .{ .compaction_end = result } };
                i += 1;
            }
            if (self.preparing == null) return self.outputs[0..i];
        }
        if (change.steer) |user| {
            self.steering.appendAssumeCapacity(user);
            self.steering_bytes += change.steer_size;
            self.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = user.id, .turn = user.turn.? } } };
            return self.outputs[0 .. i + 1];
        }
        if (change.preparation) |prep| {
            self.preparing = prep.turn;
            if (change.begin_turn) {
                self.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = prep.turn, .turn = prep.turn } } };
                self.outputs[i + 1] = .{ .event = .{ .turn_start = prep.turn } };
                return self.outputs[0 .. i + 2];
            }
            if (change.window != null) @memcpy(self.steering.items, prep.steering);
            self.preparation_ticket = change.discover.?;
            self.outputs[i] = .{ .effect = .{ .discover = self.initialQuery(change.discover.?) } };
            return self.outputs[0 .. i + 1];
        }
        if (change.tool) |f| {
            self.active.?.response.deinit(self.gpa);
            self.active.?.tool = f;
            if (f.script) |script| {
                if (script.ready) self.pump = change.timestamp;
                return self.launchFrames(change.launch, i, f.ticket.id);
            }
            if (f.cancelling) {
                self.outputs[i] = .{ .effect = .{ .cancel = f.ticket } };
            } else if (f.discovery) |ticket| {
                self.paths[0] = f.arguments.object.get("path").?.string;
                self.outputs[i] = .{ .effect = .{ .discover = .{ .ticket = ticket, .binding = self.catalog.binding.?, .query = .{ .paths = &self.paths } } } };
            } else if (f.stage == .running) {
                self.outputs[i] = .{ .event = .{ .tool_start = f.ticket } };
                i += 1;
                self.outputs[i] = .{ .effect = .{ .tool = f.invocation() } };
            } else self.outputs[i] = .{ .effect = .{ .hook = f.hook(null) } };
            return self.outputs[0 .. i + 1];
        }
        const turn = self.currentTurn() orelse change.entries[0].id;
        const revision = if (change.resuming) self.active.?.config_revision else self.config.revision;
        const ref = if (change.resuming) self.active.?.model else self.model;
        const source = if (change.resuming) self.active.?.source else self.source;
        const policy = if (change.resuming) self.active.?.policy else self.retry_policy;
        const options = if (change.resuming) self.active.?.options else self.model_options;
        if (self.preparing != null) {
            self.preparing = null;
            if (change.end != null and change.end.?.status == .cancelled and self.preparation_ticket != null) {
                self.outputs[i] = .{ .effect = .{ .cancel = self.preparation_ticket.? } };
                i += 1;
            }
            self.preparation_ticket = null;
            self.steering.clearRetainingCapacity();
            self.steering_bytes = 0;
        } else if (self.active) |*active| {
            active.response.deinit(self.gpa);
            self.active = null;
            if (!change.resuming) {
                self.steering.clearRetainingCapacity();
                self.steering_bytes = 0;
            }
        } else {
            self.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = turn, .turn = turn } } };
            self.outputs[i + 1] = .{ .event = .{ .turn_start = turn } };
            i += 2;
        }
        if (change.next) |ticket| self.active = .{ .preview_bytes = change.preview_bytes, .config_revision = revision, .model = ref, .source = source, .turn = turn, .ticket = ticket, .retry_at = change.retry_at, .policy = policy, .options = options };
        if (change.retry_at) |due| {
            const next = change.next.?;
            self.outputs[i] = .{ .event = .{ .retry_start = .{ .ticket = next, .due_ms = due } } };
            self.outputs[i + 1] = .{ .effect = .{ .timer = .{ .ticket = next, .due_ms = due } } };
            return self.outputs[0 .. i + 2];
        }
        if (change.next) |ticket| return self.request(ticket, i, change.request_items);
        self.outputs[i] = .{ .event = .{ .turn_end = change.end.? } };
        return self.outputs[0 .. i + 1];
    }

    pub fn measuredAfter(self: *const Thread) ?usize {
        return self.measuredFor(self.model);
    }

    fn measuredFor(self: *const Thread, target: model.ModelRef) ?usize {
        var n = self.entries.items.len;
        var index = self.context.items.len;
        while (n > 0) {
            n -= 1;
            const row = self.entries.items[n];
            if (row.data == .compaction or (row.data == .message and row.data.message == .system)) return null;
            if (!window.visible(self.entries.items, n)) continue;
            if (row.data.message == .assistant) {
                const ref = row.data.message.assistant.model;
                if (!std.mem.eql(u8, ref.id, target.id) or !std.mem.eql(u8, ref.provider, target.provider)) return null;
                return index;
            }
            index -= 1;
        }
        return null;
    }

    fn request(self: *Thread, ticket: Ticket, index: usize, projected: ?[]const msg.Message) []const Output {
        self.outputs[index] = .{ .event = .{ .step_start = ticket } };
        self.outputs[index + 1] = .{ .effect = .{ .model = .{
            .ticket = ticket,
            .model = self.active.?.model,
            .config_revision = self.active.?.config_revision,
            .instructions = self.system.rendered orelse self.instructions,
            .items = projected orelse self.context.items,
            .measured_after = if (projected != null) null else self.measuredFor(self.active.?.model),
            .tools = self.declared.frozen(),
            .cutoff = self.requestCutoff(),
            .source = self.active.?.source,
            .options = self.active.?.options,
        } } };
        return self.outputs[0 .. index + 2];
    }

    fn attemptUsage(self: *const Thread, seq: *ids.IdSequence, timestamp: u64, status_: storage.AttemptStatus, usage: ?model.Usage) !Entry {
        const active = self.active.?;
        return .{ .id = try seq.take(ids.EntryId), .turn = active.turn, .timestamp = timestamp, .data = .{ .usage = .{
            .model = active.model,
            .ticket = active.ticket,
            .status = status_,
            .usage = usage orelse .{},
        } } };
    }

    fn receive(self: *Thread, e: stream.ModelEvent) ![]const Output {
        const active = &self.active.?;
        switch (e.data) {
            .began => |begin| {
                var seq = self.sequence;
                const id = active.assistant orelse try seq.take(ids.EntryId);
                const call_id = if (begin.part == .arguments) try seq.take(ids.CallId) else null;
                try active.response.begin(self.gpa, begin, call_id);
                self.sequence = seq;
                if (active.assistant != null) return &.{};
                active.assistant = id;
                return self.one(.{ .message_start = .{ .id = id, .ticket = e.ticket, .role = .assistant } });
            },
            inline .delta, .ended => |data| {
                const bytes = try active.response.append(self.gpa, data.index, data.block, data.part, if (e.data == .delta) e.data.delta.text else e.data.ended.snapshot, e.data == .ended);
                if (bytes.len == 0 or data.part == .arguments) return &.{};
                return self.one(.{ .message_update = .{
                    .id = active.assistant.?,
                    .ticket = e.ticket,
                    .delta = .{ .index = data.index, .block = data.block, .part = data.part, .text = bytes },
                } });
            },
            .finished => |response| {
                if (response.failure) |failure| {
                    if (failure.kind == .context_overflow and !self.control.overflow) return self.overflow(e.timestamp, response.usage);
                    if (active.policy.delay(active.ticket.attempt, failure)) |delay| {
                        var arena = Arena.init(self.gpa);
                        errdefer arena.deinit();
                        var seq = self.sequence;
                        const row = try self.attemptUsage(&seq, e.timestamp, .failed, response.usage);
                        return self.submit(&arena, seq, .{
                            .entries = &.{row},
                            .timestamp = e.timestamp,
                            .resuming = true,
                            .next = try active.ticket.retry(),
                            .retry_at = try std.math.add(u64, e.timestamp, delay),
                            .notices = if (active.ticket.attempt > 1) &.{.{ .retry_end = active.ticket }} else &.{},
                        });
                    }
                }
                return self.finish(e.timestamp, if (response.failure == null and response.status == .completed) .completed else .failed, response, response.usage);
            },
        }
    }

    fn overflow(self: *Thread, timestamp: u64, usage: ?model.Usage) ![]const Output {
        const count = projection.cut(self.context.items, self.compaction != null, 0) catch |err| switch (err) {
            error.NothingToCompact => return self.finish(timestamp, .failed, null, usage),
            else => return err,
        };
        const binding = self.summaryBinding();
        const chunk_end = try schedule.chunkEnd(self.gpa, binding, self.context.items[0..count], 0, null) orelse return self.finish(timestamp, .failed, null, usage);
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var seq = self.sequence;
        const rows = &[_]Entry{try self.attemptUsage(&seq, timestamp, .failed, usage)};
        var control = self.control;
        control.overflow = true;
        control.requested = null;
        const job: storage.SummaryJob = .{ .end = chunk_end, .reason = .overflow, .ticket = .{ .id = try seq.take(ids.CallId) }, .binding = binding, .before = try schedule.estimate(self, self.system, self.context.items, null), .from = try schedule.boundary(self, rows, count, self.context.items.len), .count = @intCast(count) };
        return self.submit(&arena, seq, .{ .timestamp = timestamp, .entries = rows, .control = control, .summary = job, .preparation = .{ .turn = self.active.?.turn, .steering = self.steering.items }, .notices = &.{.{ .step_end = .{ .ticket = self.active.?.ticket, .status = .failed } }} });
    }

    fn finish(self: *Thread, timestamp: u64, status_: storage.TurnStatus, response: ?stream.Finished, usage: ?model.Usage) ![]const Output {
        const active = &self.active.?;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var seq = self.sequence;
        const pending = self.steering.items;
        const more = status_ == .completed and pending.len != 0;
        var rows: std.ArrayList(Entry) = .empty;
        defer rows.deinit(self.gpa);
        var items: std.ArrayList(msg.Message) = .empty;
        defer items.deinit(self.gpa);
        var notifications: [4]event.Event = undefined;
        var before = std.ArrayList(event.Event).initBuffer(&notifications);

        if (active.ticket.attempt > 1) before.appendAssumeCapacity(.{ .retry_end = active.ticket });
        if (status_ == .completed) {
            const id = active.assistant orelse try seq.take(ids.EntryId);
            const content = try active.response.finish(a, response.?.content, &seq, self.declared.len != 0);
            var calls: usize = 0;
            for (content) |block| if (block == .tool_call) {
                calls += 1;
            };
            if (calls > 32 or ((response.?.refused or active.response.refused) and calls != 0)) return error.InvalidStream;
            const assistant: msg.Message = .{ .assistant = .{
                .model = active.model,
                .source = try continuation.retain(a, content, response.?.content, active.source),
                .content = content,
                .stop_reason = if (calls != 0) .tool_calls else if (response.?.refused or active.response.refused) .refusal else .stop,
                .usage = usage,
            } };
            _ = try wire.encodedSize(assistant);
            if (calls != 0) {
                const change = try dispatch.prepare(self, a, &seq, timestamp, .{ .start = .{ .turn = active.turn, .id = id, .timestamp = timestamp, .data = .{ .message = assistant } } });
                return self.submit(&arena, seq, change);
            }
            if (active.assistant == null) before.appendAssumeCapacity(.{ .message_start = .{
                .id = id,
                .ticket = active.ticket,
                .role = .assistant,
            } });
            before.appendAssumeCapacity(.{ .message_end = .{ .id = id, .ticket = active.ticket, .message = try continuation.publicMessage(a, assistant) } });
            try rows.append(self.gpa, .{ .id = id, .turn = active.turn, .timestamp = timestamp, .data = .{ .message = assistant } });
            try items.append(self.gpa, assistant);
        } else if (active.retry_at == null) {
            // A timer reserves the next ticket but has not issued a request.
            const outcome: storage.AttemptStatus = if (status_ == .cancelled) .cancelled else if (self.loading != null) .interrupted else .failed;
            try rows.append(self.gpa, try self.attemptUsage(&seq, timestamp, outcome, usage));
        }

        before.appendAssumeCapacity(.{ .step_end = .{ .ticket = active.ticket, .status = status_ } });
        try rows.appendSlice(self.gpa, pending);
        var end: storage.TurnEnd = .{ .turn = active.turn, .status = status_ };
        var next_ticket: ?Ticket = null;
        if (more) {
            for (pending) |p| try items.append(self.gpa, p.data.message);
            next_ticket = .{ .id = try seq.take(ids.CallId) };
        } else {
            if (pending.len != 0) {
                const unprocessed = try a.alloc(ids.EntryId, pending.len);
                for (pending, unprocessed) |p, *id| id.* = p.id;
                end.unprocessed = unprocessed;
            }
            try rows.append(self.gpa, .{ .id = try seq.take(ids.EntryId), .turn = active.turn, .timestamp = timestamp, .data = .{ .turn_end = end } });
        }
        return self.submit(&arena, seq, .{
            .timestamp = timestamp,
            .entries = rows.items,
            .items = items.items,
            .notices = before.items,
            .next = next_ticket,
            .end = if (more) null else end,
            .cancel = if (status_ == .cancelled and self.loading == null) active.ticket else null,
        });
    }
};

test {
    _ = @import("thread/tests.zig");
}
