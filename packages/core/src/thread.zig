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
const wire = @import("message/wire.zig");
const input_data = @import("thread/prompt.zig");
const state_mod = @import("thread/state.zig");
const Allocator = std.mem.Allocator;
const Arena = std.heap.ArenaAllocator;
const Entry = storage.Entry;
const Ticket = ids.Ticket;

pub const default_system = state_mod.default_system;
const max_steering = 128;
const max_key_bytes = 1024;
const max_steering_bytes = 4 * 1024 * 1024;

pub const Prompt = state_mod.Prompt;
pub const Options = state_mod.Options;
pub const ConfigPatch = state_mod.ConfigPatch;
pub const Output = state_mod.Output;
pub const ThreadStatus = state_mod.ThreadStatus;
pub const Settings = state_mod.Settings;
pub const Capabilities = state_mod.Capabilities;
pub const StoreState = state_mod.StoreState;
pub const Phase = state_mod.Phase;
pub const Exchange = state_mod.Exchange;
pub const Runtime = state_mod.Runtime;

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

pub const Thread = struct {
    gpa: Allocator,
    id: ids.ThreadId,
    settings: Settings,
    caps: Capabilities,
    store: StoreState = .{},
    phase: Phase = .idle,
    exchange: Exchange = .none,
    runtime: Runtime,

    pub fn available(self: *const Thread) tools.Catalog {
        return self.caps.available();
    }

    pub fn summaryBinding(self: *const Thread) model.Binding {
        return self.settings.summaryBinding();
    }

    pub fn currentTurn(self: *const Thread) ?ids.EntryId {
        return self.phase.turn();
    }

    pub fn summaryJob(self: *const Thread) ?storage.SummaryJob {
        return self.phase.summaryJob();
    }

    pub fn hasPendingCommit(self: *const Thread) bool {
        return self.exchange == .commit;
    }

    pub fn history(self: *const Thread) []const Entry {
        return self.store.entries.items;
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
            .gpa = gpa,
            .id = options.id,
            .settings = .{
                .model = bound.ref,
                .instructions = try a.dupe(u8, options.instructions),
                .source = bound.source,
                .model_options = options.model_options,
                .inherited_options = options.model_options,
                .inherited_reserve = options.reserve_tokens,
                .inherited_keep = options.keep_recent_tokens,
                .limits = .{ .context_window = options.context_window, .max_output_tokens = options.max_output_tokens, .reserve_tokens = options.reserve_tokens, .keep_recent_tokens = options.keep_recent_tokens },
                .images = options.images,
                .compaction_model = try cloneCompaction(a, options.compaction_model),
                .retry_policy = options.retry_policy,
                .durable = options.durable,
                .hooks = options.hooks,
                .disabled_tools = disabled_names,
                .output_retention_days = options.output_retention_days,
                .output_directory = if (options.output_directory) |dir| try a.dupe(u8, dir) else null,
            },
            .caps = .{
                .env = if (options.env) |e| try e.clone(env_arena.allocator()) else null,
                .arena = undefined,
            },
            .runtime = .{
                .attachment_arena = Arena.init(gpa),
                .request_arena = Arena.init(gpa),
            },
        };
        self.caps.catalog = try environment.catalogFor(&self, env_arena.allocator(), self.caps.env, options.code_mode or options.external_tools.len != 0 or options.offline_namespaces.len != 0, options.external_tools);
        self.caps.offline_namespaces = try environment.copyOffline(env_arena.allocator(), options.offline_namespaces, self.caps.catalog.external);
        self.caps.arena = env_arena;
        if (self.caps.catalog.code_prompt) |prompt_text| self.caps.system.codemode = try a.dupe(u8, prompt_text);
        try self.store.owners.append(gpa, arena);
        return self;
    }

    pub fn deinit(self: *Thread) void {
        self.exchange.deinit();
        self.phase.deinit(self.gpa);
        self.runtime.deinit(self.gpa);
        self.caps.deinit();
        self.store.deinit(self.gpa);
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
        if (self.caps.catalog.code_prompt == null) return error.CodeModeDisabled;
        if (self.exchange == .commit or self.exchange == .restore or self.runtime.pump != null) return error.Busy;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var next: tools.Catalog = .{ .definitions = self.caps.catalog.definitions[0 .. self.caps.catalog.definitions.len - 1] };
        try @import("codemode/catalog.zig").enable(&next, arena.allocator(), try environment.externalFor(self, arena.allocator(), defs));
        next.binding = self.caps.catalog.binding;
        const namespaces = try environment.copyOffline(arena.allocator(), offline, next.external);
        const filtered = try environment.filter(arena.allocator(), next, self.settings.config);
        if (self.caps.registry) |*owner| owner.deinit();
        self.caps.registry = arena;
        self.caps.offline_namespaces = namespaces;
        self.caps.filtered = filtered;
        self.caps.catalog.directory = next.directory;
        self.caps.catalog.external = next.external;
        self.caps.catalog.code_prompt = next.code_prompt;
    }

    pub fn isOffline(self: *const Thread, name: []const u8) bool {
        if (self.available().code_prompt == null or self.settings.config.disabled(name)) return false;
        const dot = std.mem.findScalar(u8, name, '.') orelse return false;
        for (self.settings.disabled_tools) |disabled| if (std.mem.eql(u8, disabled, name)) return false;
        for (self.caps.offline_namespaces) |ns| if (std.mem.eql(u8, ns, name[0..dot])) return true;
        return false;
    }

    pub fn pendingBinding(self: *const Thread) ?@FieldType(event.Event, "binding_required") {
        if (self.phase != .active) return null;
        const tool = self.phase.active.tool orelse return null;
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
        switch (self.exchange) {
            .commit, .restore, .lookup => return .waiting,
            .discover => return .running,
            .none => {},
        }
        return switch (self.phase) {
            .idle => .idle,
            .summarizing, .preparing => .running,
            .active => |active| blk: {
                if (active.tool) |f| {
                    if (f.stage == .before or f.stage == .after) break :blk .waiting;
                    if (f.script) |script| for (script.slots) |slot| {
                        if (slot.frame.waitingBinding() or slot.frame.stage == .before or slot.frame.stage == .after) break :blk .waiting;
                    };
                }
                if (active.reads) |reads| for (reads.slots) |slot| {
                    if (slot == .open and (slot.open.stage == .before or slot.open.stage == .after)) break :blk .waiting;
                };
                break :blk .running;
            },
        };
    }

    /// Begin a restore on a fresh durable instance. The driver must hold the
    /// writer lease before reading state or processing any returned action.
    pub fn restore(self: *Thread, timestamp: u64) ![]const Output {
        if (self.exchange != .none or !self.settings.durable or self.store.position.revision != 0) return error.Busy;
        self.exchange = .{ .restore = timestamp };
        self.runtime.outputs[0] = .{ .effect = .{ .load = .{ .id = self.id, .ticket = restore_ticket } } };
        return self.runtime.outputs[0..1];
    }

    /// Validate recovery against the original binding supplied to init. Apply
    /// the host's effective preference only to subsequent logical requests.
    pub fn restoreWithNext(self: *Thread, timestamp: u64, next: model.Binding) ![]const Output {
        return self.restoreWithModels(timestamp, next, self.settings.compaction_model);
    }

    /// Initialize with the bindings of the frozen request. A new selection
    /// takes effect after validation, never midway through a summary.
    pub fn restoreWithModels(self: *Thread, timestamp: u64, next: model.Binding, compaction: ?model.Binding) ![]const Output {
        if (self.status() != .idle or self.store.position.revision != 0 or !self.settings.durable) return error.Busy;
        const a = self.store.owners.items[0].allocator();
        self.settings.after_restore = .{ .conversation = try next.clone(a), .compaction = try cloneCompaction(a, compaction) };
        return self.restore(timestamp);
    }

    const restore_ticket: Ticket = .{ .id = @fromBackingInt(1) };

    fn restoreInput(self: *Thread, input: Input) ![]const Output {
        const timestamp = self.exchange.restore;
        if (input != .loaded) return error.Busy;
        const loaded = input.loaded;
        if (!std.meta.eql(loaded.ticket, restore_ticket) or loaded.result != .snapshot) return &.{};
        var fresh = try Thread.init(self.gpa, .{
            .id = self.id,
            .model = self.settings.model,
            .instructions = self.settings.instructions,
            .durable = true,
            .source = self.settings.source,
            .model_options = self.settings.model_options,
            .images = self.settings.images,
            .compaction_model = self.settings.compaction_model,
            .context_window = self.settings.limits.context_window,
            .max_output_tokens = self.settings.limits.max_output_tokens,
            .reserve_tokens = self.settings.limits.reserve_tokens,
            .keep_recent_tokens = self.settings.limits.keep_recent_tokens,
            .retry_policy = self.settings.retry_policy,
            .env = self.caps.env,
            .hooks = self.settings.hooks,
            .output_retention_days = self.settings.output_retention_days,
            .output_directory = self.settings.output_directory,
            .disabled_tools = self.settings.disabled_tools,
            .code_mode = self.caps.catalog.code_prompt != null,
            .external_tools = self.caps.catalog.external,
            .offline_namespaces = self.caps.offline_namespaces,
        });
        errdefer fresh.deinit();
        const active = try @import("thread/recovery.zig").load(&fresh, loaded.result.snapshot);
        if (self.settings.after_restore) |next| {
            const a = fresh.store.owners.items[0].allocator();
            fresh.settings.bind(try next.conversation.clone(a));
            fresh.settings.inherited_options = next.conversation.options;
            fresh.settings.compaction_model = try cloneCompaction(a, next.compaction);
        }
        fresh.settings.applyPreferences();
        fresh.caps.filtered = try environment.filter(fresh.store.owners.items[0].allocator(), fresh.caps.catalog, fresh.settings.config);
        const had_work = active != null or fresh.phase != .idle;
        switch (fresh.phase) {
            .summarizing => |s| {
                // An unpublished standalone summary is abandoned on restart.
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                var seq = fresh.store.sequence;
                var change: changes.Change = .{ .timestamp = timestamp, .interrupted = true };
                var job = s.job;
                const resume_job = job.reason != .standalone and !job.invalidated;
                if (job.retry_at == null) {
                    change.entries = try arena.allocator().dupe(Entry, &.{try fresh.summaryUsage(&seq, timestamp, .interrupted, null)});
                }
                if (resume_job and job.retry_at != null) {
                    fresh.runtime.outputs[0] = .{ .effect = .{ .timer = .{ .ticket = job.ticket, .due_ms = job.retry_at.? } } };
                    arena.deinit();
                } else {
                    if (resume_job and job.ticket.attempt <= job.retry_policy.max_retries) {
                        job.ticket = try job.ticket.retry();
                        job.binding = try job.binding.clone(arena.allocator());
                        change.summary = job;
                        change.preparation = .{ .turn = s.turn.?, .steering = fresh.store.steering.items };
                    } else {
                        change.summary_end = .failed;
                        try prepare.advance(&fresh, arena.allocator(), &seq, &change, if (job.reason == .overflow) .failed else .start);
                    }
                    _ = try fresh.submit(&arena, seq, change);
                }
            },
            .preparing => {
                _ = try fresh.continuePreparation(timestamp, .start);
            },
            .idle => if (active) |ex| {
                fresh.phase = .{ .active = .{
                    .preview_bytes = ex.preview_bytes,
                    .config_revision = ex.config_revision,
                    .model = ex.model,
                    .source = ex.source,
                    .turn = ex.turn,
                    .ticket = ex.ticket,
                    .retry_at = ex.retry_at,
                    .policy = ex.retry_policy,
                    .options = ex.options,
                    .tool = ex.tool,
                    .reads = ex.reads,
                } };
                if (ex.tool != null or ex.reads != null) {
                    const bound = ex.binding != null and fresh.caps.catalog.binding != null and std.mem.eql(u8, ex.binding.?, fresh.caps.catalog.binding.?);
                    _ = try fresh.toolStep(timestamp, .{ .recover = bound });
                } else if (!ex.cancelling and ex.retry_at != null) {
                    fresh.runtime.outputs[0] = .{ .effect = .{ .timer = .{ .ticket = ex.ticket, .due_ms = ex.retry_at.? } } };
                } else if (ex.cancelling or ex.ticket.attempt > ex.retry_policy.max_retries) {
                    _ = try fresh.finish(timestamp, if (ex.cancelling) .cancelled else .failed, null, null, true);
                } else {
                    var arena = Arena.init(self.gpa);
                    errdefer arena.deinit();
                    var seq = fresh.store.sequence;
                    const row = try fresh.attemptUsage(&seq, timestamp, .interrupted, null);
                    _ = try fresh.submit(&arena, seq, .{
                        .timestamp = timestamp,
                        .entries = &.{row},
                        .next = try ex.ticket.retry(),
                        .resuming = true,
                    });
                }
            },
            .active => unreachable,
        }
        self.deinit();
        self.* = fresh;
        return self.runtime.outputs[0..@intFromBool(had_work)];
    }

    pub fn step(self: *Thread, input: Input) ![]const Output {
        const config_commit = self.exchange == .commit and self.exchange.commit.change.config != null;
        if (self.caps.catalog.code_prompt == null and self.runtime.pump == null and input != .configure and !config_commit)
            return self.stepOnce(input);
        if (self.exchange != .commit and self.runtime.pump == null) _ = self.runtime.attachment_arena.reset(.free_all);
        // Reserve before accepting input. A committed script continuation may
        // immediately produce the next commit, without a host polling effect.
        try self.runtime.batch.ensureTotalCapacity(self.gpa, 384);
        if (self.runtime.pump == null) {
            const out = try self.stepOnce(input);
            if (self.runtime.pump == null) return out;
            self.runtime.batch.clearRetainingCapacity();
            self.runtime.batch.appendSliceAssumeCapacity(out);
        }
        while (self.runtime.pump) |timestamp| {
            self.runtime.pump = null;
            const out = self.toolStep(timestamp, if (self.runtime.revoking) .restrict else .run_script) catch |err| {
                self.runtime.vm.reset(self.gpa);
                self.runtime.pump = timestamp;
                return err;
            };
            self.runtime.revoking = false;
            if (out.len > self.runtime.batch.capacity - self.runtime.batch.items.len) return error.ScriptLimit;
            self.runtime.batch.appendSliceAssumeCapacity(out);
        }
        return self.runtime.batch.items;
    }

    fn lookupInput(self: *Thread, input: Input) ![]const Output {
        if (input != .loaded) return error.Busy;
        const reply = input.loaded;
        if (!std.meta.eql(reply.ticket, self.exchange.lookup.ticket)) return &.{};
        var query = self.exchange.lookup;
        self.exchange = .none;
        if (reply.result == .failed) {
            query.arena.deinit();
            return self.reject(.{ .kind = .storage, .message = "Could not verify the prior request receipt." });
        }
        if (reply.result != .lookup) {
            self.exchange = .{ .lookup = query };
            return &.{};
        }
        errdefer self.exchange = .{ .lookup = query };
        const out = if (reply.result.lookup) |line| blk: {
            const row = try storage.codec.decodeLine(query.arena.allocator(), line);
            if (!projection.same(row.request_id, query.prompt.request_id) or row.data != .message or row.data.message != .user) return error.Corrupt;
            if (!input_data.sameContent(query.prompt.content, row.data.message.user.content)) break :blk self.reject(.{ .kind = .request_conflict, .message = "Request ID already belongs to different input." });
            break :blk self.one(.{ .input_accepted = .{ .entry = row.id, .turn = row.turn.? } });
        } else try self.prompt(query.prompt, null, true);
        query.arena.deinit();
        return out;
    }

    fn initialDiscoveryInput(self: *Thread, input: Input) ![]const Output {
        if (input != .discovered) return error.Busy;
        const response = input.discovered;
        if (!self.matches(response, self.exchange.discover.ticket)) return &.{};
        var query = self.exchange.discover;
        self.exchange = .none;
        errdefer self.exchange = .{ .discover = query };
        const out = if (response.result == .found)
            self.prompt(query.prompt, response.result.found, true) catch |err| switch (err) {
                error.InvalidMaterials, error.MessageTooLarge => self.discoveryFailed(),
                else => return err,
            }
        else
            self.discoveryFailed();
        query.arena.deinit();
        return out;
    }

    fn stepOnce(self: *Thread, input: Input) ![]const Output {
        switch (self.exchange) {
            .commit => return self.storageInput(input),
            .restore => return self.restoreInput(input),
            .lookup => return self.lookupInput(input),
            .discover => return self.initialDiscoveryInput(input),
            .none => {},
        }
        if (input == .configure) {
            if (self.runtime.pump != null) return error.Busy;
            const selection = input.configure;
            var arena = Arena.init(self.gpa);
            errdefer arena.deinit();
            var config = try selection.apply(self.settings.config);
            var binding = try (selection.binding orelse self.settings.conversationBinding()).clone(arena.allocator());
            if (selection.binding != null) config.model = if (selection.inherit) null else binding.ref;
            const defaults = if (selection.binding) |target| target.options else self.settings.inherited_options;
            binding.options = config.options(defaults);
            try config.ownDisabled(arena.allocator());
            const revoke = try dispatch.revocations(self, arena.allocator(), config);
            return self.submit(&arena, self.store.sequence, .{ .timestamp = selection.timestamp, .binding = binding, .inherited_options = defaults, .config = config, .revoke = revoke });
        }
        switch (self.phase) {
            .preparing => |prep| switch (input) {
                .prompt => |p| return self.prompt(p, null, false),
                .cancel => |target| return if (target.turn == prep.turn) self.continuePreparation(target.timestamp, .cancelled) else &.{},
                .discovered => |response| {
                    if (!self.matches(response, prep.ticket orelse return &.{})) return &.{};
                    if (response.result == .failed) return self.continuePreparation(response.timestamp, .failed);
                    return self.continuePreparation(response.timestamp, .{ .discovered = response.result.found }) catch |err| switch (err) {
                        error.InvalidMaterials, error.MessageTooLarge => self.continuePreparation(response.timestamp, .failed),
                        else => return err,
                    };
                },
                else => return &.{},
            },
            .summarizing => return self.summaryInput(input),
            .idle, .active => {},
        }

        const parent = if (self.phase == .active) self.phase.active.tool else null;
        const reads = if (self.phase == .active) self.phase.active.reads else null;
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
                if (self.phase != .active) return &.{};
                const active = self.phase.active;
                const due = active.retry_at orelse return &.{};
                if (!std.meta.eql(wake.ticket, active.ticket) or wake.timestamp < due) return &.{};
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                return self.submit(&arena, self.store.sequence, .{ .timestamp = wake.timestamp, .next = active.ticket, .resuming = true });
            },
            .tool_progress => |r| {
                const f = frame orelse return &.{};
                if (f.stage != .running or f.cancelling or !std.meta.eql(f.ticket, r.ticket) or r.output.len > 50 * 1024 or !std.unicode.utf8ValidateSlice(r.output)) return &.{};
                try self.runtime.progress.ensureTotalCapacity(self.gpa, r.output.len);
                self.runtime.progress.clearRetainingCapacity();
                self.runtime.progress.appendSliceAssumeCapacity(r.output);
                return self.one(.{ .tool_update = .{ .ticket = r.ticket, .output = self.runtime.progress.items } });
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
                if (self.phase != .active) return &.{};
                const active = self.phase.active;
                if (target.turn != active.turn) return &.{};
                if (frame != null or reads != null) {
                    if (active.cancelling()) return &.{};
                    return self.toolStep(target.timestamp, .cancel);
                }
                return self.finish(target.timestamp, .cancelled, null, null, false);
            },
            .model_event => |e| {
                if (frame != null or reads != null or self.phase != .active) return &.{};
                const active = self.phase.active;
                if (active.retry_at != null or !std.meta.eql(e.ticket, active.ticket)) return &.{};
                return self.receive(e) catch |err| switch (err) {
                    error.InvalidStream => self.failStream(e),
                    error.InvalidMessage, error.MessageTooLarge => self.finish(e.timestamp, .failed, null, null, false),
                    else => return err,
                };
            },
        }
    }

    /// Copy the latest confirmed conversation into a fresh destination.
    pub fn forkFrom(self: *Thread, parent: *const Thread, timestamp: u64) ![]const Output {
        if (self.id == parent.id or self.status() != .idle or parent.status() != .idle or self.store.position.revision != 0) return error.Busy;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var seq = parent.store.sequence;
        return self.submit(&arena, seq, try window.forkChange(arena.allocator(), self, parent, &seq, timestamp));
    }

    fn compact(self: *Thread, timestamp: u64, keep: u32) ![]const Output {
        if (self.phase == .active) {
            if (self.settings.control.requested != null or self.phase.active.cancelling()) return &.{};
            var arena = Arena.init(self.gpa);
            errdefer arena.deinit();
            var control = self.settings.control;
            control.requested = keep;
            return self.submit(&arena, self.store.sequence, .{ .timestamp = timestamp, .queue_compact = true, .control = control });
        }
        const count = try projection.cut(self.store.context.items, self.store.compaction != null, keep);
        var seq = self.store.sequence;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const binding = self.summaryBinding();
        const chunk_end = try schedule.chunkEnd(self.gpa, binding, self.store.context.items[0..count], 0, null) orelse return error.SummaryStepTooLarge;
        const job: storage.SummaryJob = .{ .end = chunk_end, .ticket = .{ .id = try seq.take(ids.CallId) }, .binding = binding, .from = try window.start(self, count), .count = std.math.cast(u32, count) orelse return error.HistoryLimit };
        return self.submit(&arena, seq, .{ .timestamp = timestamp, .summary = job });
    }

    fn summaryInput(self: *Thread, input: Input) ![]const Output {
        const s = &self.phase.summarizing;
        const job = s.job;
        switch (input) {
            .compact => return &.{},
            .cancel => |target| {
                if (s.turn != null and target.turn == s.turn.?) return self.continuePreparation(target.timestamp, .cancelled);
                return &.{};
            },
            .cancel_compaction => |target| return if (job.reason == .standalone and target.id == (job.first_id orelse job.ticket.id)) self.endSummary(target.timestamp, .cancelled, null) else &.{},
            .wake => |wake| {
                const due = job.retry_at orelse return &.{};
                if (!std.meta.eql(wake.ticket, job.ticket) or wake.timestamp < due) return &.{};
                if (job.invalidated) return self.endSummary(wake.timestamp, .failed, null);
                var next = job;
                next.retry_at = null;
                var arena = Arena.init(self.gpa);
                errdefer arena.deinit();
                return self.submit(&arena, self.store.sequence, .{
                    .timestamp = wake.timestamp,
                    .summary = next,
                    .preparation = if (s.turn) |turn| .{ .turn = turn, .steering = self.store.steering.items } else null,
                });
            },
            .model_event => |event_| {
                if (job.retry_at != null or !std.meta.eql(event_.ticket, job.ticket)) return &.{};
                switch (event_.data) {
                    .began => |part| s.stream.begin(self.gpa, part, null) catch |err| switch (err) {
                        error.InvalidStream => return self.endSummary(event_.timestamp, .failed, null),
                        else => return err,
                    },
                    inline .delta, .ended => |part| {
                        _ = s.stream.append(self.gpa, part.index, part.block, part.part, if (event_.data == .delta) event_.data.delta.text else event_.data.ended.snapshot, event_.data == .ended) catch |err| switch (err) {
                            error.InvalidStream => return self.endSummary(event_.timestamp, .failed, null),
                            else => return err,
                        };
                    },
                    .finished => |response| return self.endSummary(event_.timestamp, if (response.status == .completed and response.failure == null and !response.refused and !s.stream.refused) .completed else .failed, response),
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
        var seq = self.store.sequence;
        var change: changes.Change = .{ .timestamp = timestamp };
        if (action == .cancelled and self.phase == .summarizing) {
            change.summary_end = .cancelled;
            if (self.phase.summarizing.job.retry_at == null)
                change.entries = try arena.allocator().dupe(Entry, &.{try self.summaryUsage(&seq, timestamp, .cancelled, null)});
        }
        try prepare.advance(self, arena.allocator(), &seq, &change, action);
        return self.submit(&arena, seq, change);
    }

    fn summaryUsage(self: *const Thread, seq: *ids.IdSequence, timestamp: u64, status_: storage.AttemptStatus, response: ?stream.Finished) !Entry {
        const s = self.phase.summarizing;
        return .{ .id = try seq.take(ids.EntryId), .turn = if (s.job.reason == .standalone) null else s.turn, .timestamp = timestamp, .data = .{ .usage = .{
            .ticket = s.job.ticket,
            .model = s.job.binding.ref,
            .usage = if (response) |r| r.usage orelse .{} else .{},
            .summary = true,
            .status = status_,
        } } };
    }

    fn endSummary(self: *Thread, timestamp: u64, status_: storage.TurnStatus, response: ?stream.Finished) ![]const Output {
        const s = &self.phase.summarizing;
        const job = s.job;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var seq = self.store.sequence;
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
                        .preparation = if (s.turn) |turn| .{ .turn = turn, .steering = self.store.steering.items } else null,
                    });
                }
            }
        }
        var text = if (status_ == .completed and !job.invalidated) blk: {
            const content = s.stream.finish(a, response.?.content, &seq, false) catch |err| switch (err) {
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
            schedule.smallerChunk(self.store.context.items, job)
        else if (text != null and job.end < job.count)
            try schedule.chunkEnd(self.gpa, job.binding, self.store.context.items[0..job.count], job.end, text)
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
                .preparation = if (s.turn) |turn| .{ .turn = turn, .steering = self.store.steering.items } else null,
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
            if (!self.settings.durable) {
                change.receipts = try window.receipts(a, self.gpa, self.history(), job.from);
                try self.store.archived.ensureUnusedCapacity(self.gpa, change.receipts.len);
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
        var seq = self.store.sequence;
        const change = try dispatch.prepare(self, arena.allocator(), &seq, timestamp, action);
        return self.submit(&arena, seq, change);
    }

    fn failStream(self: *Thread, e: stream.ModelEvent) ![]const Output {
        const usage = if (e.data == .finished) e.data.finished.usage else null;
        return self.finish(e.timestamp, .failed, null, usage, false) catch |err| switch (err) {
            error.InvalidMessage => self.finish(e.timestamp, .failed, null, null, false),
            else => return err,
        };
    }

    fn one(self: *Thread, value: event.Event) []const Output {
        self.runtime.outputs[0] = .{ .event = value };
        return self.runtime.outputs[0..1];
    }

    fn reject(self: *Thread, failure: event.InputError) []const Output {
        return self.one(.{ .input_rejected = failure });
    }

    fn duplicate(self: *Thread, p: Prompt, key: ids.RequestId) ?[]const Output {
        for ([_][]const Entry{ self.store.steering.items, self.store.entries.items }) |list| {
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
        return std.meta.eql(response.ticket, ticket) and std.mem.eql(u8, response.binding, self.caps.catalog.binding orelse return false);
    }

    fn initialQuery(self: *Thread, ticket: Ticket) discovery.Request {
        return .{ .ticket = ticket, .binding = self.caps.catalog.binding.?, .query = .initial, .retained_paths = window.paths(self.store.context.items, self.caps.env.?.fs.id, &self.runtime.retained_paths) };
    }

    fn discoveryFailed(self: *Thread) []const Output {
        return self.reject(.{ .kind = .discovery, .message = "Could not load project instructions." });
    }

    fn prompt(self: *Thread, p: Prompt, found: ?discovery.Materials, checked: bool) ![]const Output {
        if (self.phase == .active and self.phase.active.cancelling()) return self.reject(.{ .kind = .cancelling, .message = "Turn is being cancelled." });
        const invalid: event.InputError = .{ .kind = .invalid_input, .message = "Invalid prompt." };
        const large: event.InputError = .{ .kind = .input_too_large, .message = "Prompt exceeds the input limit." };
        if (p.content.len == 0) return self.reject(invalid);
        if (p.content.len > 1024) return self.reject(large);
        if (p.request_id) |key| {
            if (key.len > max_key_bytes) return self.reject(large);
            if (key.len == 0 or !std.unicode.utf8ValidateSlice(key)) return self.reject(invalid);
            if (self.duplicate(p, key)) |output| return output;
        }
        if (self.store.steering.items.len >= max_steering) return self.reject(large);
        // Reserve room for queued guidance and a terminal response.
        if (self.settings.durable and (self.store.history_bytes > storage.codec.max_history - storage.codec.max_segment or
            self.store.entries.items.len > storage.codec.max_rows - max_steering - 4)) return self.reject(large);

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
        var seq = self.store.sequence;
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
            if (self.settings.durable and !std.meta.eql(self.store.window_start, storage.Location{})) {
                const ticket: Ticket = .{ .id = try self.store.sequence.take(ids.CallId) };
                self.exchange = .{ .lookup = .{ .arena = arena, .ticket = ticket, .prompt = .{ .content = owned, .timestamp = p.timestamp, .request_id = key } } };
                self.runtime.outputs[0] = .{ .effect = .{ .load = .{ .ticket = ticket, .id = self.id, .lookup = .{ .key = key, .before = self.store.window_start, .position = self.store.position } } } };
                return self.runtime.outputs[0..1];
            }
            const digest = window.Receipt.hash(key);
            for (self.store.archived.items) |receipt| {
                if (!std.meta.eql(receipt.key, digest)) continue;
                const content = window.Receipt.hash(try user.data.message.encode(a));
                arena.deinit();
                if (!std.meta.eql(receipt.content, content)) return self.reject(.{ .kind = .request_conflict, .message = "Request ID already belongs to different input." });
                return self.one(.{ .input_accepted = .{ .entry = receipt.entry, .turn = receipt.turn } });
            }
        }
        if (self.currentTurn() != null) {
            if (size > max_steering_bytes - self.store.steering_bytes) {
                arena.deinit();
                return self.reject(large);
            }
            try self.store.steering.ensureUnusedCapacity(self.gpa, 1);
            return self.submit(&arena, seq, .{ .timestamp = p.timestamp, .steer = user, .steer_size = size });
        }

        if (self.phase == .summarizing) {
            return self.submit(&arena, seq, .{ .timestamp = p.timestamp, .entries = &.{user}, .items = &.{user.data.message}, .begin_turn = true, .preparation = .{ .turn = user.id } });
        }
        if (self.caps.env != null and self.caps.refresh and found == null) {
            const query: Ticket = .{ .id = try self.store.sequence.take(ids.CallId) };
            self.exchange = .{ .discover = .{ .arena = arena, .ticket = query, .prompt = .{ .content = owned, .timestamp = p.timestamp, .request_id = user.request_id } } };
            self.runtime.outputs[0] = .{ .effect = .{ .discover = self.initialQuery(query) } };
            return self.runtime.outputs[0..1];
        }

        const system = if (found) |data| try projection.System.initial(a, self.caps.env.?, self.available(), data) else if (self.caps.refresh and self.caps.env == null) projection.System{ .codemode = self.available().code_prompt } else self.caps.system;
        var entries: [2]Entry = undefined;
        entries[0] = user;
        const first = !self.caps.baseline;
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
            .system = if (first or self.caps.refresh or declaration != null) system else null,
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
        if (change.next != null and !change.resuming) {
            try prepare.refreshDirectory(self, owner.allocator(), &seq, &change);
        }
        if (change.window != null) {
            // The old window may own the latest model selection.
            const a = owner.allocator();
            change.binding = try self.settings.conversationBinding().clone(a);
            change.config = self.settings.config;
            if (self.settings.config.model) |ref| change.config.?.model = try ref.clone(a);
        }
        if (change.config) |*config| {
            if (change.window != null or change.fork) try config.ownDisabled(owner.allocator());
            change.filtered = try environment.filter(owner.allocator(), self.caps.catalog, config.*);
        }
        if (change.window != null and change.code_store == null) change.code_store = try owner.allocator().dupe(u8, self.store.code_store);
        if (change.system) |*system| {
            if (system.rendered == null or !projection.same(system.instructions, self.caps.system.instructions)) try system.render(owner.allocator(), self.settings.instructions);
        }
        if (change.next != null or (change.end != null and self.settings.control.requested != null)) {
            var preview = Arena.init(self.gpa);
            defer preview.deinit();
            if (change.next != null) {
                _ = self.runtime.request_arena.reset(.free_all);
                if (change.resuming) try schedule.replay(self, &change);
                try continuation.prepare(self, &change);
            }
            const check = if (self.phase.preparingTurn() != null) schedule.verifyContinuation(self, preview.allocator(), &change) else schedule.plan(self, preview.allocator(), &seq, &change);
            check catch |err| switch (err) {
                error.ContextOverflow => {
                    if (self.currentTurn() == null) return err;
                    try schedule.failTurn(self, owner.allocator(), &seq, &change);
                },
                else => return err,
            };
        }
        if (change.summary) |*job| {
            if (self.phase != .summarizing) {
                job.retry_policy = self.settings.retry_policy;
                job.config_revision = self.settings.config.revision;
            }
            if (job.retry_at == null) change.chunk_items = try schedule.chunkItems(self, owner.allocator(), job.*, change.items);
        }
        try self.store.entries.ensureUnusedCapacity(self.gpa, change.entries.len);
        try self.store.context.ensureUnusedCapacity(self.gpa, change.items.len);
        try self.store.owners.ensureUnusedCapacity(self.gpa, 1);
        var base = self.store.position;
        var scratch = Arena.init(self.gpa);
        defer if (!self.settings.durable) scratch.deinit();
        errdefer if (self.settings.durable) scratch.deinit();
        const a = scratch.allocator();
        var intent: ?storage.Commit = null;
        if (change.cancel != null) {
            base = try base.advance(&.{});
            if (self.settings.durable) {
                const ticket = Ticket{ .id = try seq.take(ids.CallId) };
                var execution = changes.activeSnapshot(self);
                execution.cancelling = true;
                intent = try changes.encode(a, self.store.position, .{
                    .id = self.id,
                    .config = self.settings.config,
                    .position = base,
                    .next_id = seq.next,
                    .updated_at = change.timestamp,
                    .usage = self.store.usage,
                    .code_store = storage.Blob.of(self.store.code_store),
                    .compaction = self.store.compaction,
                    .execution = execution,
                }, ticket, &.{});
            }
        }
        var state: storage.State = .{
            .config = change.config orelse self.settings.config,
            .code_store = storage.Blob.of(change.code_store orelse self.store.code_store),
            .id = self.id,
            .position = try base.advance(change.entries),
            .updated_at = change.timestamp,
            .next_id = seq.next,
            .usage = if (change.fork) .{} else try changes.accumulate(self.store.usage, change.entries),
            .compaction = self.store.compaction,
            .summary = change.summary orelse if (change.preparation != null and change.summary_end == null) self.phase.summaryJob() else null,
            .preparation = change.preparation,
            .control = change.control orelse self.settings.control,
            .execution = null,
        };
        var fork: ?changes.Fork = null;
        if (change.fork and self.settings.durable) {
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
            state.summary = self.phase.summaryJob();
            if (state.summary) |*job| {
                if (self.settings.compaction_model == null and change.binding != null) {
                    const old = job.binding;
                    const new = change.binding.?;
                    if (!projection.same(old.ref.provider, new.ref.provider) or !projection.same(old.ref.id, new.ref.id) or
                        !projection.same(old.source, new.source) or old.images != new.images or
                        old.context_window != new.context_window or old.max_output_tokens != new.max_output_tokens or !std.meta.eql(old.options, new.options)) job.invalidated = true;
                }
            }
            if (self.phase == .active) state.execution = changes.activeSnapshot(self);
            if (self.phase.preparingTurn()) |turn| state.preparation = .{ .turn = turn, .steering = self.store.steering.items };
        }
        if (!self.settings.durable) {
            const start = self.apply(owner.*, state, change);
            if (change.cancel) |ticket| {
                std.mem.copyBackwards(Output, self.runtime.outputs[2..][0..start.len], start);
                self.runtime.outputs[0] = .{ .event = .{ .committed = .{ .position = base, .entries = &.{} } } };
                self.runtime.outputs[1] = .{ .effect = .{ .cancel = ticket } };
                return self.runtime.outputs[0 .. start.len + 2];
            }
            return start;
        }
        const pending = try changes.buildPending(self, owner.*, &scratch, &seq, base, state, change, fork, intent);
        self.exchange = .{ .commit = pending };
        return self.sendCommit();
    }

    fn requestCutoff(self: *const Thread) ids.EntryId {
        return prepare.cutoff(self.store.entries.items).?;
    }

    fn retryCommit(self: *Thread) ![]const Output {
        const pending = &self.exchange.commit;
        const c = if (pending.stages.len != 0) &pending.stages[0] else if (pending.intent) |*intent| intent else &pending.commit;
        c.ticket = try c.ticket.retry();
        pending.verifying = false;
        return self.sendCommit();
    }

    fn sendCommit(self: *Thread) []const Output {
        self.runtime.outputs[0] = .{ .effect = .{ .commit = self.exchange.commit.current() } };
        return self.runtime.outputs[0..1];
    }

    fn confirm(self: *Thread, receipt: storage.Receipt) []const Output {
        const pending = &self.exchange.commit;
        const candidate = pending.current();
        if (!std.meta.eql(candidate.receipt(), receipt)) return &.{};
        pending.verifying = false;
        if (pending.stages.len != 0) {
            pending.stages = pending.stages[1..];
            return self.sendCommit();
        }
        for (candidate.fork_prefix) |part| self.store.history_bytes += part.size;
        if (pending.intent != null) {
            self.store.position = candidate.position;
            pending.intent = null;
            self.runtime.outputs[0] = .{ .event = .{ .committed = .{ .position = candidate.position, .entries = &.{} } } };
            self.runtime.outputs[1] = .{ .effect = .{ .cancel = pending.change.cancel.? } };
            self.runtime.outputs[2] = .{ .effect = .{ .commit = pending.commit } };
            return self.runtime.outputs[0..3];
        }
        const result = self.apply(pending.payload, pending.state, pending.change);
        pending.scratch.deinit();
        self.exchange = .none;
        return result;
    }

    fn storageInput(self: *Thread, input: Input) ![]const Output {
        const pending = &self.exchange.commit;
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
                    if (!pending.change.begin_turn and pending.change.steer == null and (self.phase != .idle or pending.change.summary != null or pending.change.fork)) return error.StorageUnavailable;
                    // A delayed acknowledgement must never match a new prompt.
                    self.store.sequence.next = pending.state.next_id;
                    pending.deinit();
                    self.exchange = .none;
                    return self.reject(.{ .kind = .storage, .message = "Prompt was not published." });
                }
                pending.verifying = true;
                self.runtime.outputs[0] = .{ .effect = .{ .load = .{ .ticket = candidate.ticket, .id = self.id, .verify = candidate } } };
                return self.runtime.outputs[0..1];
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
        self.phase.active.response.deinit(self.gpa);
        self.phase.active.reads = change.reads;
        return self.launchFrames(change.launch, start, null);
    }

    fn launchFrames(self: *Thread, frames: []const tools.Frame, start: usize, parent: ?ids.CallId) []const Output {
        var i = start;
        for (frames, 0..) |child, n| {
            if (child.cancelling) {
                self.runtime.outputs[i] = .{ .effect = .{ .cancel = child.ticket } };
            } else if (child.discovery) |ticket| {
                self.runtime.child_paths[n][0] = child.arguments.object.get("path").?.string;
                self.runtime.outputs[i] = .{ .effect = .{ .discover = .{ .ticket = ticket, .binding = self.caps.catalog.binding.?, .query = .{ .paths = &self.runtime.child_paths[n] } } } };
            } else if (child.waitingBinding()) {
                self.runtime.outputs[i] = .{ .event = .{ .binding_required = .{ .name = child.name, .ticket = child.ticket } } };
            } else if (child.stage == .running) {
                self.runtime.outputs[i] = .{ .event = .{ .tool_start = child.ticket } };
                i += 1;
                self.runtime.outputs[i] = .{ .effect = .{ .tool = child.invocation() } };
            } else self.runtime.outputs[i] = .{ .effect = .{ .hook = child.hook(parent) } };
            i += 1;
        }
        return self.runtime.outputs[0..i];
    }

    fn apply(self: *Thread, payload: Arena, state: storage.State, change: changes.Change) []const Output {
        self.settings.config = state.config;
        if (change.binding) |binding| self.settings.bind(binding);
        if (change.inherited_options) |options| self.settings.inherited_options = options;
        if (change.config != null) {
            self.settings.applyPreferences();
            self.caps.filtered = change.filtered;
            if (change.revoke.len != 0) {
                self.runtime.revoking = true;
                self.runtime.pump = change.timestamp;
            }
        }
        if (change.config != null and change.window == null and self.phase == .summarizing and state.summary != null) {
            self.phase.summarizing.job = state.summary.?;
        }
        if (self.runtime.vm.machine) |m| {
            if (change.end != null or change.next != null or (change.tool != null and (change.tool.?.script == null or change.tool.?.ticket.id != m.parent or change.tool.?.cancelling or change.tool.?.script.?.stopping))) self.runtime.vm.reset(self.gpa);
        }
        if (change.window) |retained| {
            self.store.archived.appendSliceAssumeCapacity(change.receipts);
            self.store.window_start = self.phase.summarizing.job.from;
            for (self.store.owners.items[1..]) |*owner| owner.deinit();
            self.store.owners.items.len = 1;
            self.store.entries.clearRetainingCapacity();
            self.store.entries.appendSliceAssumeCapacity(retained);
            self.store.context.clearRetainingCapacity();
            self.caps.system = .{};
            self.caps.declared = .{};
            self.caps.baseline = false;
            self.caps.refresh = true;
            self.store.history_bytes = 0;
            for (retained) |row| self.store.history_bytes += @intCast(row.lineSize() catch unreachable);
        }
        self.settings.control = if (change.end != null) .{} else state.control;
        if (change.code_store) |bytes| self.store.code_store = bytes;
        self.store.compaction = state.compaction;
        self.store.owners.appendAssumeCapacity(payload);
        self.store.entries.appendSliceAssumeCapacity(change.entries);
        self.store.context.appendSliceAssumeCapacity(change.items);
        if (change.system) |system| {
            self.caps.system = system;
            for (change.entries) |row| {
                if (row.data == .message and row.data.message == .system) self.caps.declared.apply(row.data.message.system);
            }
            self.caps.baseline = true;
            self.caps.refresh = false;
        }
        self.store.sequence.next = state.next_id;
        self.store.usage = state.usage;
        if (self.settings.durable) {
            const prior = if (self.store.position.segment == state.position.segment) self.store.position.offset else 0;
            self.store.history_bytes += @intCast(state.position.offset - prior);
        }
        self.store.position = state.position;
        var i: usize = 0;
        for (change.notices) |notice| {
            self.runtime.outputs[i] = .{ .event = notice };
            i += 1;
        }
        self.runtime.outputs[i] = .{ .event = .{ .committed = .{ .position = state.position, .entries = change.public_entries, .attachments = change.attachments } } };
        i += 1;
        for (change.revoke) |ticket| {
            self.runtime.outputs[i] = .{ .effect = .{ .cancel = ticket } };
            i += 1;
        }
        if (change.reads != null) return self.applyReads(change, i);
        if (change.fork or change.queue_compact or (change.config != null and change.window == null)) return self.runtime.outputs[0..i];

        const prior_turn = self.phase.turn();
        const prior_prep_ticket = if (self.phase == .preparing) self.phase.preparing.ticket else null;
        if (self.phase == .summarizing) {
            const prior = self.phase.summarizing.job;
            if (!change.interrupted and prior.ticket.attempt > 1 and (change.summary_end != null or (change.summary != null and prior.retry_at == null))) {
                self.runtime.outputs[i] = .{ .event = .{ .retry_end = prior.ticket } };
                i += 1;
            }
        }
        if (change.summary) |job| {
            self.phase.deinit(self.gpa);
            if (change.end) |end| {
                self.runtime.outputs[i] = .{ .event = .{ .turn_end = end } };
                i += 1;
            }
            const waiting_turn = if (change.preparation) |prep| prep.turn else null;
            if (change.preparation) |prep| if (change.begin_turn) {
                self.runtime.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = prep.turn, .turn = prep.turn } } };
                self.runtime.outputs[i + 1] = .{ .event = .{ .turn_start = prep.turn } };
                i += 2;
            };
            self.phase = .{ .summarizing = .{ .job = job, .turn = waiting_turn } };
            if (job.retry_at) |due| {
                self.runtime.outputs[i] = .{ .event = .{ .retry_start = .{ .ticket = job.ticket, .due_ms = due } } };
                self.runtime.outputs[i + 1] = .{ .effect = .{ .timer = .{ .ticket = job.ticket, .due_ms = due } } };
                return self.runtime.outputs[0 .. i + 2];
            }
            if (!change.interrupted and job.first_id == null and job.ticket.attempt == 1) {
                self.runtime.outputs[i] = .{ .event = .{ .compaction_start = job.ticket } };
                i += 1;
            }
            self.runtime.outputs[i] = .{ .effect = .{ .model = .{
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
            return self.runtime.outputs[0 .. i + 1];
        }
        if (change.summary_end) |result| {
            if (result == .cancelled) {
                self.runtime.outputs[i] = .{ .effect = .{ .cancel = self.phase.summarizing.job.ticket } };
                i += 1;
            }
            self.phase.deinit(self.gpa);
            if (!change.interrupted) {
                self.runtime.outputs[i] = .{ .event = .{ .compaction_end = result } };
                i += 1;
            }
            if (prior_turn == null) return self.runtime.outputs[0..i];
        }
        if (change.steer) |user| {
            self.store.steering.appendAssumeCapacity(user);
            self.store.steering_bytes += change.steer_size;
            self.runtime.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = user.id, .turn = user.turn.? } } };
            return self.runtime.outputs[0 .. i + 1];
        }
        if (change.preparation) |prep| {
            if (change.begin_turn) {
                self.phase.summarizing.turn = prep.turn;
                self.runtime.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = prep.turn, .turn = prep.turn } } };
                self.runtime.outputs[i + 1] = .{ .event = .{ .turn_start = prep.turn } };
                return self.runtime.outputs[0 .. i + 2];
            }
            if (change.window != null) @memcpy(self.store.steering.items, prep.steering);
            self.phase = .{ .preparing = .{ .turn = prep.turn, .ticket = change.discover.? } };
            self.runtime.outputs[i] = .{ .effect = .{ .discover = self.initialQuery(change.discover.?) } };
            return self.runtime.outputs[0 .. i + 1];
        }
        if (change.tool) |f| {
            self.phase.active.response.deinit(self.gpa);
            self.phase.active.tool = f;
            if (f.script) |script| {
                if (script.ready) self.runtime.pump = change.timestamp;
                return self.launchFrames(change.launch, i, f.ticket.id);
            }
            if (f.cancelling) {
                self.runtime.outputs[i] = .{ .effect = .{ .cancel = f.ticket } };
            } else if (f.discovery) |ticket| {
                self.runtime.paths[0] = f.arguments.object.get("path").?.string;
                self.runtime.outputs[i] = .{ .effect = .{ .discover = .{ .ticket = ticket, .binding = self.caps.catalog.binding.?, .query = .{ .paths = &self.runtime.paths } } } };
            } else if (f.stage == .running) {
                self.runtime.outputs[i] = .{ .event = .{ .tool_start = f.ticket } };
                i += 1;
                self.runtime.outputs[i] = .{ .effect = .{ .tool = f.invocation() } };
            } else self.runtime.outputs[i] = .{ .effect = .{ .hook = f.hook(null) } };
            return self.runtime.outputs[0 .. i + 1];
        }

        const turn = prior_turn orelse change.entries[0].id;
        const revision = if (change.resuming) self.phase.active.config_revision else self.settings.config.revision;
        const ref = if (change.resuming) self.phase.active.model else self.settings.model;
        const source = if (change.resuming) self.phase.active.source else self.settings.source;
        const policy = if (change.resuming) self.phase.active.policy else self.settings.retry_policy;
        const options = if (change.resuming) self.phase.active.options else self.settings.model_options;
        self.phase.deinit(self.gpa);
        if (prior_turn != null) {
            if (change.end != null and change.end.?.status == .cancelled and prior_prep_ticket != null) {
                self.runtime.outputs[i] = .{ .effect = .{ .cancel = prior_prep_ticket.? } };
                i += 1;
            }
            if (!change.resuming) self.store.clearSteering();
        } else {
            self.runtime.outputs[i] = .{ .event = .{ .input_accepted = .{ .entry = turn, .turn = turn } } };
            self.runtime.outputs[i + 1] = .{ .event = .{ .turn_start = turn } };
            i += 2;
        }
        if (change.next) |ticket| self.phase = .{ .active = .{
            .preview_bytes = change.preview_bytes,
            .config_revision = revision,
            .model = ref,
            .source = source,
            .turn = turn,
            .ticket = ticket,
            .retry_at = change.retry_at,
            .policy = policy,
            .options = options,
        } };
        if (change.retry_at) |due| {
            const next = change.next.?;
            self.runtime.outputs[i] = .{ .event = .{ .retry_start = .{ .ticket = next, .due_ms = due } } };
            self.runtime.outputs[i + 1] = .{ .effect = .{ .timer = .{ .ticket = next, .due_ms = due } } };
            return self.runtime.outputs[0 .. i + 2];
        }
        if (change.next) |ticket| return self.request(ticket, i, change.request_items);
        self.runtime.outputs[i] = .{ .event = .{ .turn_end = change.end.? } };
        return self.runtime.outputs[0 .. i + 1];
    }

    pub fn measuredAfter(self: *const Thread) ?usize {
        return window.measuredFor(self, self.settings.model);
    }

    fn request(self: *Thread, ticket: Ticket, index: usize, projected: ?[]const msg.Message) []const Output {
        const active = self.phase.active;
        self.runtime.outputs[index] = .{ .event = .{ .step_start = ticket } };
        self.runtime.outputs[index + 1] = .{ .effect = .{ .model = .{
            .ticket = ticket,
            .model = active.model,
            .config_revision = active.config_revision,
            .instructions = self.caps.system.rendered orelse self.settings.instructions,
            .items = projected orelse self.store.context.items,
            .measured_after = if (projected != null) null else window.measuredFor(self, active.model),
            .tools = self.caps.declared.frozen(),
            .cutoff = self.requestCutoff(),
            .source = active.source,
            .options = active.options,
        } } };
        return self.runtime.outputs[0 .. index + 2];
    }

    fn attemptUsage(self: *const Thread, seq: *ids.IdSequence, timestamp: u64, status_: storage.AttemptStatus, usage: ?model.Usage) !Entry {
        const active = self.phase.active;
        return .{ .id = try seq.take(ids.EntryId), .turn = active.turn, .timestamp = timestamp, .data = .{ .usage = .{
            .model = active.model,
            .ticket = active.ticket,
            .status = status_,
            .usage = usage orelse .{},
        } } };
    }

    fn receive(self: *Thread, e: stream.ModelEvent) ![]const Output {
        const active = &self.phase.active;
        switch (e.data) {
            .began => |begin| {
                var seq = self.store.sequence;
                const id = active.assistant orelse try seq.take(ids.EntryId);
                const call_id = if (begin.part == .arguments) try seq.take(ids.CallId) else null;
                try active.response.begin(self.gpa, begin, call_id);
                self.store.sequence = seq;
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
                    if (failure.kind == .context_overflow and !self.settings.control.overflow) return self.overflow(e.timestamp, response.usage);
                    if (active.policy.delay(active.ticket.attempt, failure)) |delay| {
                        var arena = Arena.init(self.gpa);
                        errdefer arena.deinit();
                        var seq = self.store.sequence;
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
                return self.finish(e.timestamp, if (response.failure == null and response.status == .completed) .completed else .failed, response, response.usage, false);
            },
        }
    }

    fn overflow(self: *Thread, timestamp: u64, usage: ?model.Usage) ![]const Output {
        const count = projection.cut(self.store.context.items, self.store.compaction != null, 0) catch |err| switch (err) {
            error.NothingToCompact => return self.finish(timestamp, .failed, null, usage, false),
            else => return err,
        };
        const binding = self.summaryBinding();
        const chunk_end = try schedule.chunkEnd(self.gpa, binding, self.store.context.items[0..count], 0, null) orelse return self.finish(timestamp, .failed, null, usage, false);
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        var seq = self.store.sequence;
        const rows = &[_]Entry{try self.attemptUsage(&seq, timestamp, .failed, usage)};
        var control = self.settings.control;
        control.overflow = true;
        control.requested = null;
        const active = self.phase.active;
        const job: storage.SummaryJob = .{ .end = chunk_end, .reason = .overflow, .ticket = .{ .id = try seq.take(ids.CallId) }, .binding = binding, .before = try schedule.estimate(self, self.caps.system, self.store.context.items, null), .from = try schedule.boundary(self, rows, count, self.store.context.items.len), .count = @intCast(count) };
        return self.submit(&arena, seq, .{ .timestamp = timestamp, .entries = rows, .control = control, .summary = job, .preparation = .{ .turn = active.turn, .steering = self.store.steering.items }, .notices = &.{.{ .step_end = .{ .ticket = active.ticket, .status = .failed } }} });
    }

    fn finish(self: *Thread, timestamp: u64, status_: storage.TurnStatus, response: ?stream.Finished, usage: ?model.Usage, recovering: bool) ![]const Output {
        const active = &self.phase.active;
        var arena = Arena.init(self.gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var seq = self.store.sequence;
        const pending = self.store.steering.items;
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
            const content = try active.response.finish(a, response.?.content, &seq, self.caps.declared.len != 0);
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
            const outcome: storage.AttemptStatus = if (status_ == .cancelled) .cancelled else if (recovering) .interrupted else .failed;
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
            .cancel = if (status_ == .cancelled and !recovering) active.ticket else null,
        });
    }
};

test {
    _ = @import("thread/tests.zig");
}
