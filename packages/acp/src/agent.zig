//! Bidirectional ACP v2 Agent bridging Octoii Thread + host.Driver + DiskStore.
//! Single-owner session worker design: each ManagedSession has one worker task
//! that exclusively owns `Thread.step` and `Driver.drive`, while RPC handlers
//! communicate with it through a synchronized mailbox (`Driver.Controls`).
const std = @import("std");
const core = @import("octoii_core");
const ext = @import("octoii_extensions");
const host = @import("octoii_host");
const protocol = @import("protocol.zig");
const transport_mod = @import("transport.zig");

const Allocator = std.mem.Allocator;
const Io = std.Io;
const Dir = Io.Dir;
const V = std.json.Value;
const Text = []const u8;
const eql = std.mem.eql;

pub const Transport = transport_mod.Transport;

pub const ProviderResolver = struct {
    context: *anyopaque,
    resolve: *const fn (*anyopaque, Allocator, core.ModelRef) anyerror!core.Provider,
};

pub const PermissionMode = enum {
    auto,
    prompt,
};

pub const ElicitationQuery = struct {
    server: Text,
    tool_call_id: ?Text = null,
    message: Text,
    mode: union(enum) {
        form: V,
        url: struct {
            url: Text,
            elicitation_id: Text,
        },
    },
};

pub const ElicitationAnswer = union(enum) {
    accept: ?V,
    decline,
    cancel,
};

pub const Elicitor = struct {
    context: *anyopaque,
    ask: *const fn (*anyopaque, Io, Allocator, ElicitationQuery) anyerror!ElicitationAnswer,
    complete_url: *const fn (*anyopaque, Text) void,
    supports_form: bool = false,
    supports_url: bool = false,
};

pub const McpAttachment = struct {
    context: *anyopaque,
    definitions: []const core.ToolDefinition,
    call_fn: *const fn (*anyopaque, Io, Allocator, core.Invocation, u64) anyerror!core.ToolResult,
    refresh_fn: ?*const fn (*anyopaque) anyerror!void = null,
    deinit_fn: *const fn (*anyopaque) void,
};

pub const McpBridge = struct {
    context: *anyopaque,
    attach: *const fn (*anyopaque, Io, Allocator, Text, []const protocol.McpServer, Elicitor) anyerror!McpAttachment,
};

pub const AuthHandler = struct {
    context: *anyopaque,
    methods: *const fn (*anyopaque, Allocator) anyerror![]const protocol.AuthMethod,
    status: ?*const fn (*anyopaque, Allocator) anyerror!protocol.AuthStatusResponse = null,
    login: *const fn (*anyopaque, Allocator, Text) anyerror!void,
    logout: *const fn (*anyopaque, Allocator) anyerror!void,
};

pub const Options = struct {
    gpa: Allocator,
    io: Io,
    transport: Transport,
    user_dir: Dir,
    threads_dir: Dir,
    home: Text,
    environ_map: *const std.process.Environ.Map,
    config: host.config.Config,
    http_client: *std.http.Client,
    provider_override: ?ProviderResolver = null,
    allow_shell: bool = false,
    skills: bool = false,
    heuristics: bool = false,
    model_override: ?Text = null,
    permission_mode: PermissionMode = .auto,
    mcp_bridge: ?McpBridge = null,
    auth_handler: ?AuthHandler = null,
};

const PromptCommand = struct {
    ctrl: *host.driver.PromptControl,
    images: []const []const u8 = &.{},
};

const ResumeCommand = struct {
    replay_from: ?protocol.ReplayFrom = null,
    patches: []const core.ConfigPatch = &.{},
    new_model: ?[]u8 = null,
    new_reasoning: ?[]u8 = null,
    mcp_servers: []const protocol.McpServer = &.{},
    done: *Io.Event,
    err: ?anyerror = null,
};

const Command = union(enum) {
    prompt: PromptCommand,
    configure: *host.driver.ConfigureControl,
    resume_sync: *ResumeCommand,
    cancel,
    stop,
};

const ParsedInitialConfig = struct {
    model: ?Text = null,
    reasoning: ?Text = null,
};

const RememberedCall = struct {
    id: core.CallId,
    name: []u8,
    raw_input_json: []u8,
};

const ManagedSession = struct {
    agent: *Agent,
    id: core.ThreadId,
    id_hex: [32]u8,
    cwd: []u8,
    root: []u8,
    title: ?[]u8 = null,
    title_dirty: bool = false,
    updated_at_ms: std.atomic.Value(u64) = .init(0),
    arena: std.heap.ArenaAllocator,
    images_arena: std.heap.ArenaAllocator,
    disk: host.DiskStore,
    fs: host.NativeFS = .{},
    shell: ?host.NativeShell = null,
    log_dir: Dir,
    heuristics_store: ext.heuristics.FileStore,
    heuristics_enabled: bool,
    heuristic_defs: []const core.ToolDefinition = &.{},
    mcp: ?McpAttachment = null,
    mcp_servers_arena: std.heap.ArenaAllocator,
    mcp_servers: []const protocol.McpServer = &.{},
    tools_enabled: bool,
    stale_reasoning_clear: bool = false,
    next_binding: core.ModelBinding,
    initial_model_explicit: bool = false,
    initial_reasoning_explicit: bool = false,
    initial_reasoning_value: ?core.Reasoning = null,
    initial_config_flushed: bool = false,
    thread: core.Thread,
    driver: host.Driver,
    pending_recovery: ?[]const core.Output = null,

    // Worker coordination
    mailbox_lock: Io.Mutex = .init,
    mailbox: std.ArrayList(Command) = .empty,
    wake: Io.Event = .unset,
    worker: ?Io.Future(void) = null,
    published: std.atomic.Value(bool) = .init(false),
    running: std.atomic.Value(bool) = .init(false),
    waiting_action: std.atomic.Value(bool) = .init(false),
    cancel_requested: std.atomic.Value(bool) = .init(false),
    closing: std.atomic.Value(bool) = .init(false),

    // Per-session remembered permission decisions (guarded by policy_lock)
    policy_lock: Io.Mutex = .init,
    allow_always_tools: std.ArrayList([]u8) = .empty,
    reject_always_tools: std.ArrayList([]u8) = .empty,

    // Per-turn observation scratch (owned by worker)
    emitted_running: bool = false,
    emitted_idle: bool = false,
    last_refusal: bool = false,
    current_compaction_id: ?core.CallId = null,
    calls: std.ArrayList(RememberedCall) = .empty,

    // Current prompt/config selection snapshot (guarded by mailbox_lock)
    current_model: []u8,
    current_reasoning: []u8,

    fn create(
        agent: *Agent,
        id: core.ThreadId,
        cwd: Text,
        resuming: bool,
        initial_model: ?Text,
        initial_reasoning: ?Text,
        mcp_servers: []const protocol.McpServer,
    ) !*ManagedSession {
        const gpa = agent.opts.gpa;
        const io = agent.opts.io;
        const self = try gpa.create(ManagedSession);
        errdefer gpa.destroy(self);

        var arena = std.heap.ArenaAllocator.init(gpa);
        errdefer arena.deinit();
        const a = arena.allocator();

        var images_arena = std.heap.ArenaAllocator.init(gpa);
        errdefer images_arena.deinit();

        var mcp_servers_arena = std.heap.ArenaAllocator.init(gpa);
        errdefer mcp_servers_arena.deinit();

        const owned_cwd = try gpa.dupe(u8, cwd);
        errdefer gpa.free(owned_cwd);
        const root_dir = try findRoot(io, cwd, agent.opts.home, gpa);
        errdefer gpa.free(root_dir);

        var disk = if (resuming)
            try host.DiskStore.open(io, agent.opts.threads_dir, id)
        else
            try host.DiskStore.create(io, agent.opts.threads_dir, id);
        errdefer disk.deinit();

        const config = agent.opts.config;
        var preference: ?core.ModelRef = null;
        var preferred_reasoning: ?core.Reasoning = null;
        var frozen: ?core.ModelRef = null;
        var frozen_source: ?Text = null;
        var updated_ms: u64 = nowMs(io);
        var loaded_title: ?[]u8 = null;
        errdefer if (loaded_title) |t| gpa.free(t);

        if (resuming) {
            const state_bytes = try disk.dir.readFileAlloc(io, "state.json", a, .limited(6 * 1024 * 1024));
            const saved_state = try core.decodeState(a, state_bytes);
            if (saved_state.id != id) return error.WrongThread;
            preference = saved_state.config.model;
            preferred_reasoning = saved_state.config.reasoning;
            updated_ms = saved_state.updated_at;
            if (saved_state.execution) |ex| {
                if (!ex.cancelling) {
                    frozen = ex.model;
                    frozen_source = ex.source;
                }
            }
            const raw_title = host.config.readOptional(a, io, disk.dir, "title") catch "";
            if (raw_title.len != 0) loaded_title = try gpa.dupe(u8, raw_title);
        } else {
            const marker = try disk.dir.createFile(io, "workspace", .{ .exclusive = true, .permissions = .fromMode(0o600) });
            defer marker.close(io);
            try marker.writePositionalAll(io, cwd, 0);
            try marker.sync(io);
        }

        const selected = if (preference) |ref|
            config.lookup(ref) catch try Agent.lookupModel(config, agent.opts.model_override)
        else
            try Agent.lookupModel(config, initial_model orelse agent.opts.model_override);
        const choice = if (frozen) |ref| try config.lookup(ref) else selected;
        if (choice.def.tools != selected.def.tools) return error.ToolSetMismatch;

        const log_dir = try disk.dir.createDirPathOpen(io, "outputs", .{ .open_options = .{ .follow_symlinks = false } });
        errdefer log_dir.close(io);

        const outputs_path = try std.fs.path.join(a, &.{ agent.opts.home, ".octoii", "threads", &id.hex(), "outputs" });

        const use_heuristics = agent.opts.heuristics or config.heuristics;
        const heuristics_enabled = use_heuristics and choice.def.tools and config.enabled("execute");
        var heuristics_store = ext.heuristics.FileStore.init(agent.opts.user_dir, root_dir);
        const heuristic_defs = if (heuristics_enabled) try ext.heuristics.definitions(a) else &.{};
        var visible: std.ArrayList(core.ToolDefinition) = .empty;
        for (heuristic_defs) |tool| if (config.enabled(tool.name)) try visible.append(a, tool);

        // Pre-initialize identity fields so Elicitor callbacks bound to `self` are valid during MCP attach.
        self.agent = agent;
        self.id = id;
        self.id_hex = id.hex();
        self.cancel_requested = .init(false);

        var mcp_att: ?McpAttachment = null;
        errdefer if (mcp_att) |m| m.deinit_fn(m.context);
        var cloned_mcp_servers: []const protocol.McpServer = &.{};
        if (mcp_servers.len != 0) {
            if (!choice.def.tools or !config.enabled("execute")) return error.CodeModeDisabled;
            const bridge = agent.opts.mcp_bridge orelse return error.McpUnsupported;
            const attached = try bridge.attach(bridge.context, io, a, owned_cwd, mcp_servers, self.elicitor());
            mcp_att = attached;
            cloned_mcp_servers = try cloneMcpServers(mcp_servers_arena.allocator(), mcp_servers);
            for (attached.definitions) |tool| if (config.enabled(tool.name)) try visible.append(a, tool);
        }

        const base_instructions = (@as(core.ThreadOptions, .{ .id = id, .model = choice.ref })).instructions;
        const instructions = if (resuming) blk: {
            if (try savedInstructions(a, gpa, &disk, id)) |saved_base| break :blk saved_base;
            break :blk if (heuristics_enabled)
                try ext.heuristics.renderInstructions(a, base_instructions, try heuristics_store.interface().load(io, a))
            else
                base_instructions;
        } else if (heuristics_enabled)
            try ext.heuristics.renderInstructions(a, base_instructions, try heuristics_store.interface().load(io, a))
        else
            base_instructions;

        // Separate inherited defaults (agent.opts.config.reasoning) from explicit per-thread
        // overrides (initial_reasoning / state.config.reasoning) so clearing thought_level back
        // to "default" immediately reverts to the inherited baseline rather than the initial override.
        const model_label = try std.fmt.allocPrint(gpa, "{s}/{s}", .{ selected.ref.provider, selected.ref.id });
        errdefer gpa.free(model_label);
        const inherited_reasoning: ?core.Reasoning = if (choice.supportsReasoning()) config.reasoning else null;
        const selected_inherited_reasoning: ?core.Reasoning = if (selected.supportsReasoning()) config.reasoning else null;
        const explicit_reasoning: ?core.Reasoning = if (initial_reasoning) |r|
            (if (eql(u8, r, "default")) null else std.meta.stringToEnum(core.Reasoning, r))
        else if (preferred_reasoning) |pr|
            (if (selected.supportsReasoning()) pr else null)
        else
            null;
        const reasoning_label = try gpa.dupe(u8, if (explicit_reasoning) |r| @tagName(r) else "default");
        errdefer gpa.free(reasoning_label);

        const conversation_binding = try makeModelBinding(a, agent.opts.http_client, choice, inherited_reasoning);
        if (frozen != null and !eql(u8, frozen_source orelse return error.BindingMismatch, conversation_binding.source.?)) {
            return error.BindingMismatch;
        }
        const next_binding = try makeModelBinding(a, agent.opts.http_client, selected, selected_inherited_reasoning);

        const stale_reasoning_clear = resuming and preferred_reasoning != null and !selected.supportsReasoning();

        self.* = .{
            .agent = agent,
            .id = id,
            .id_hex = id.hex(),
            .cwd = owned_cwd,
            .root = root_dir,
            .title = loaded_title,
            .updated_at_ms = .init(updated_ms),
            .arena = arena,
            .images_arena = images_arena,
            .disk = disk,
            .log_dir = log_dir,
            .heuristics_store = heuristics_store,
            .heuristics_enabled = heuristics_enabled,
            .heuristic_defs = heuristic_defs,
            .mcp = mcp_att,
            .mcp_servers_arena = mcp_servers_arena,
            .mcp_servers = cloned_mcp_servers,
            .tools_enabled = choice.def.tools,
            .stale_reasoning_clear = stale_reasoning_clear,
            .next_binding = next_binding,
            .initial_model_explicit = (!resuming and initial_model != null),
            .initial_reasoning_explicit = (!resuming and initial_reasoning != null),
            .initial_reasoning_value = explicit_reasoning,
            .initial_config_flushed = resuming,
            .thread = undefined,
            .driver = undefined,
            .published = .init(resuming),
            .current_model = model_label,
            .current_reasoning = reasoning_label,
        };

        // Wire self-referential FS / Shell / Thread / Driver pointers after self.* is in place.
        var env: core.ExecutionEnv = .{
            .fs = self.fs.interface("local"),
            .cwd = self.cwd,
            .root = self.root,
            .home = agent.opts.home,
            .platform = @tagName(@import("builtin").os.tag),
        };
        if (agent.opts.allow_shell) {
            self.shell = try host.NativeShell.init(io, agent.opts.environ_map, self.log_dir, "local", null);
            env.shell = self.shell.?.interface();
        }

        const prompt_permissions = agent.opts.permission_mode == .prompt;
        self.thread = try core.Thread.init(gpa, .{
            .id = id,
            .model = choice.ref,
            .instructions = instructions,
            .context_window = conversation_binding.context_window,
            .max_output_tokens = conversation_binding.max_output_tokens,
            .model_options = .{ .reasoning = inherited_reasoning },
            .source = conversation_binding.source,
            .images = conversation_binding.images,
            .env = env,
            .hooks = .{ .before_tool_call = prompt_permissions },
            .durable = true,
            .output_retention_days = config.output_retention_days,
            .output_directory = outputs_path,
            .reserve_tokens = config.reserve,
            .keep_recent_tokens = config.keep,
            .code_mode = choice.def.tools,
            .external_tools = visible.items,
            .disabled_tools = if (choice.def.tools) config.disabled else &.{ "read", "write", "edit", "grep", "glob", "shell", "execute" },
        });
        errdefer self.thread.deinit();

        self.driver = .{
            .controls = .{
                .context = self,
                .wait = controlsWait,
                .poll = controlsPoll,
                .notice = controlsNotice,
                .guidance_displayed = true,
            },
            .hooks = if (prompt_permissions) .{
                .context = self,
                .before = beforeToolHook,
            } else null,
            .external = if (heuristics_enabled or self.mcp != null) .{
                .context = self,
                .call = externalCall,
                .refresh = if (self.mcp != null and self.mcp.?.refresh_fn != null) externalRefresh else null,
            } else null,
            .io = io,
            .gpa = gpa,
            .store = core.Store.init(&self.disk),
            .disk = &self.disk,
            .models = .{
                .context = self,
                .resolve = resolveProvider,
                .select = selectModelNoop,
            },
            .observer = .{
                .context = self,
                .event = observeEvent,
            },
            .skills = agent.opts.skills or config.skills,
        };

        return self;
    }

    fn elicitor(self: *ManagedSession) Elicitor {
        return .{
            .context = self,
            .ask = askElicitation,
            .complete_url = completeElicitationUrl,
            .supports_form = self.agent.client_caps.elicitation_form,
            .supports_url = self.agent.client_caps.elicitation_url,
        };
    }

    fn startWorker(self: *ManagedSession) !void {
        if (self.worker != null) return;
        self.worker = try self.agent.opts.io.concurrent(sessionLoop, .{self});
    }

    fn stopAndDestroy(self: *ManagedSession) void {
        const gpa = self.agent.opts.gpa;
        const io = self.agent.opts.io;
        self.closing.store(true, .release);
        self.cancel_requested.store(true, .release);
        self.pushCommand(.stop) catch {};
        if (self.worker) |*w| {
            w.await(io);
            self.worker = null;
        }
        if (self.mcp) |m| {
            m.deinit_fn(m.context);
            self.mcp = null;
        }
        self.mcp_servers_arena.deinit();
        self.drainMailboxOnStop();
        for (self.allow_always_tools.items) |name| gpa.free(name);
        self.allow_always_tools.deinit(gpa);
        for (self.reject_always_tools.items) |name| gpa.free(name);
        self.reject_always_tools.deinit(gpa);
        self.clearRememberedCalls();
        self.calls.deinit(gpa);
        self.mailbox.deinit(gpa);
        self.thread.deinit();
        self.log_dir.close(io);
        self.disk.deinit();
        gpa.free(self.current_model);
        gpa.free(self.current_reasoning);
        if (self.title) |t| gpa.free(t);
        gpa.free(self.cwd);
        gpa.free(self.root);
        self.images_arena.deinit();
        self.arena.deinit();
        gpa.destroy(self);
    }

    fn drainMailboxOnStop(self: *ManagedSession) void {
        const io = self.agent.opts.io;
        self.mailbox_lock.lockUncancelable(io);
        defer self.mailbox_lock.unlock(io);
        while (self.popCommandLocked()) |cmd| {
            switch (cmd) {
                .prompt => |p| {
                    p.ctrl.err = error.Closed;
                    p.ctrl.done.set(io);
                },
                .configure => |c| {
                    c.err = error.Closed;
                    c.done.set(io);
                },
                .resume_sync => |r| {
                    r.err = error.Closed;
                    r.done.set(io);
                },
                .cancel, .stop => {},
            }
        }
    }

    fn pushCommand(self: *ManagedSession, cmd: Command) !void {
        try self.mailbox_lock.lock(self.agent.opts.io);
        defer self.mailbox_lock.unlock(self.agent.opts.io);
        try self.mailbox.append(self.agent.opts.gpa, cmd);
        self.wake.set(self.agent.opts.io);
    }

    fn popCommandLocked(self: *ManagedSession) ?Command {
        if (self.mailbox.items.len == 0) return null;
        return self.mailbox.orderedRemove(0);
    }

    fn popCommand(self: *ManagedSession) !?Command {
        try self.mailbox_lock.lock(self.agent.opts.io);
        defer self.mailbox_lock.unlock(self.agent.opts.io);
        return self.popCommandLocked();
    }

    fn clearRememberedCalls(self: *ManagedSession) void {
        for (self.calls.items) |c| {
            self.agent.opts.gpa.free(c.name);
            self.agent.opts.gpa.free(c.raw_input_json);
        }
        self.calls.clearRetainingCapacity();
    }

    fn rememberCalls(self: *ManagedSession, content: []const core.AssistantContent) void {
        const gpa = self.agent.opts.gpa;
        for (content) |part| {
            if (part != .tool_call) continue;
            const tc = part.tool_call;
            var exists = false;
            for (self.calls.items) |c| if (c.id == tc.id) {
                exists = true;
                break;
            };
            if (exists) continue;
            const name = gpa.dupe(u8, tc.name) catch continue;
            const args_json = std.json.Stringify.valueAlloc(gpa, tc.arguments, .{}) catch {
                gpa.free(name);
                continue;
            };
            self.calls.append(gpa, .{ .id = tc.id, .name = name, .raw_input_json = args_json }) catch {
                gpa.free(name);
                gpa.free(args_json);
            };
        }
    }

    fn findCall(self: *const ManagedSession, id: core.CallId) ?RememberedCall {
        for (self.calls.items) |c| if (c.id == id) return c;
        return null;
    }

    fn sessionLoop(self: *ManagedSession) void {
        const io = self.agent.opts.io;
        defer self.drainMailboxOnStop();

        // If resumed from a crashed/interrupted turn, finish driving it asynchronously.
        if (self.pending_recovery) |out| {
            self.pending_recovery = null;
            self.runRecovered(out);
        }

        while (true) {
            const cmd = blk: {
                self.mailbox_lock.lock(io) catch return;
                if (self.popCommandLocked()) |c| {
                    self.mailbox_lock.unlock(io);
                    break :blk c;
                }
                if (self.closing.load(.acquire)) {
                    self.mailbox_lock.unlock(io);
                    return;
                }
                self.wake.reset();
                self.mailbox_lock.unlock(io);
                self.wake.wait(io) catch return;
                continue;
            };

            switch (cmd) {
                .stop => return,
                .cancel => {
                    // Idle cancel is a no-op; clear flag.
                    self.cancel_requested.store(false, .release);
                },
                .configure => |req| {
                    self.flushInitialConfig() catch |err| {
                        req.err = err;
                        req.done.set(io);
                        continue;
                    };
                    self.driver.configure(&self.thread, req.patch) catch |err| {
                        req.err = err;
                    };
                    if (self.disk.pending == null) {
                        self.published.store(true, .release);
                        self.flushTitleIfDirty();
                    }
                    req.done.set(io);
                },
                .resume_sync => |req| {
                    self.handleResumeSync(req, false);
                },
                .prompt => |req| {
                    self.runPrompt(req);
                },
            }
        }
    }

    fn runRecovered(self: *ManagedSession, out: []const core.Output) void {
        self.cancel_requested.store(false, .release);
        self.emitted_running = true; // state_update(running) was emitted before resume response
        self.emitted_idle = false;
        self.last_refusal = false;
        defer _ = self.images_arena.reset(.{ .retain_with_limit = 65536 });

        self.running.store(true, .release);
        defer self.running.store(false, .release);

        self.driver.drive(&self.thread, out, null) catch |err| {
            self.finishWithError(err);
            return;
        };
        if (!self.emitted_idle) {
            const reason: protocol.StopReason = if (self.cancel_requested.load(.acquire))
                .cancelled
            else if (self.last_refusal)
                .refusal
            else
                .end_turn;
            self.emitState(.{ .idle = .{ .stop_reason = reason } });
            self.emitted_idle = true;
        }
    }

    fn savePreparedImages(self: *ManagedSession, images: []const []const u8) !void {
        if (images.len == 0) return;
        var scratch = std.heap.ArenaAllocator.init(self.agent.opts.gpa);
        defer scratch.deinit();
        const a = scratch.allocator();
        for (images) |img| try self.disk.saveImage(a, img);
    }

    fn flushInitialConfig(self: *ManagedSession) !void {
        if (self.initial_config_flushed) return;
        self.initial_config_flushed = true;
        if (!self.initial_model_explicit and !self.initial_reasoning_explicit) return;
        const saved_obs = self.driver.observer;
        self.driver.observer = null;
        defer self.driver.observer = saved_obs;
        var patch: core.ConfigPatch = .{ .timestamp = nowMs(self.agent.opts.io) };
        if (self.initial_model_explicit) patch.binding = self.next_binding;
        if (self.initial_reasoning_explicit) {
            if (self.initial_reasoning_value) |r| {
                patch.reasoning = r;
            } else {
                patch.reasoning = null;
                patch.clear = &.{.reasoning};
            }
        }
        try self.driver.configure(&self.thread, patch);
        if (self.disk.pending == null) {
            self.published.store(true, .release);
            self.flushTitleIfDirty();
        }
    }

    fn runPrompt(self: *ManagedSession, req: PromptCommand) void {
        const io = self.agent.opts.io;
        self.cancel_requested.store(false, .release);
        self.emitted_running = false;
        self.emitted_idle = false;
        self.last_refusal = false;
        defer _ = self.images_arena.reset(.{ .retain_with_limit = 65536 });

        self.flushInitialConfig() catch |err| {
            req.ctrl.err = err;
            req.ctrl.done.set(io);
            return;
        };

        self.savePreparedImages(req.images) catch |err| {
            req.ctrl.err = err;
            req.ctrl.done.set(io);
            return;
        };

        const accepted = self.driver.acceptPrompt(&self.thread, req.ctrl.prompt) catch |err| {
            req.ctrl.err = err;
            req.ctrl.done.set(io);
            return;
        };

        switch (accepted) {
            .rejected => |failure| {
                req.ctrl.rejected = failure;
                req.ctrl.done.set(io);
                return;
            },
            .accepted => |ok| {
                if (self.disk.pending == null) {
                    self.published.store(true, .release);
                    self.flushTitleIfDirty();
                }
                // Immediately unblock session/prompt with { messageId }.
                req.ctrl.receipt = ok.receipt;
                req.ctrl.done.set(io);

                // Check whether a new turn actually started (duplicate idempotencyKey has no turn_start or effects).
                var has_work = false;
                for (ok.out) |item| {
                    if (item == .effect or (item == .event and item.event == .turn_start)) {
                        has_work = true;
                        break;
                    }
                }
                if (!has_work) return;

                self.running.store(true, .release);
                defer self.running.store(false, .release);

                self.emitState(.running);
                self.emitted_running = true;

                self.driver.drive(&self.thread, ok.out, null) catch |err| {
                    self.finishWithError(err);
                    return;
                };
                if (!self.emitted_idle) {
                    const reason: protocol.StopReason = if (self.cancel_requested.load(.acquire))
                        .cancelled
                    else if (self.last_refusal)
                        .refusal
                    else
                        .end_turn;
                    self.emitState(.{ .idle = .{ .stop_reason = reason } });
                    self.emitted_idle = true;
                }
            },
        }
    }

    fn handleResumeSync(self: *ManagedSession, req: *ResumeCommand, active_turn: bool) void {
        const io = self.agent.opts.io;
        defer req.done.set(io);
        var scratch = std.heap.ArenaAllocator.init(self.agent.opts.gpa);
        defer scratch.deinit();
        const a = scratch.allocator();

        // 1. Validate replayFrom cursor BEFORE mutating any config or emitting notifications.
        const start_idx: ?usize = if (req.replay_from) |rf|
            (self.findReplayStart(rf) catch |err| {
                req.err = err;
                return;
            })
        else
            null;

        // 2. Replace session-level MCP servers with the complete target set (per ACP v2).
        // When the requested set matches the already-attached set, reuse the existing
        // attachment without rejecting active turns (e.g. resume during elicitation/approval).
        if (!mcpServersEqual(self.mcp_servers, req.mcp_servers)) {
            if (active_turn and self.mcp != null) {
                req.err = error.Busy;
                return;
            }
            const config = self.agent.opts.config;
            // Pre-check Code Mode availability BEFORE spawning any new MCP subprocesses.
            if (req.mcp_servers.len != 0 and (!self.tools_enabled or !config.enabled("execute") or self.thread.caps.catalog.code_prompt == null)) {
                req.err = error.CodeModeDisabled;
                return;
            }
            var new_mcp: ?McpAttachment = null;
            // Unconditional defer (NOT errdefer, since handleResumeSync returns void)
            // guarantees any newly started MCP subprocess is torn down on every failure path.
            defer if (new_mcp) |m| m.deinit_fn(m.context);

            var next_servers_arena = std.heap.ArenaAllocator.init(self.agent.opts.gpa);
            var keep_servers_arena = false;
            defer if (!keep_servers_arena) next_servers_arena.deinit();

            var next_servers: []const protocol.McpServer = &.{};
            if (req.mcp_servers.len != 0) {
                const bridge = self.agent.opts.mcp_bridge orelse {
                    req.err = error.McpUnsupported;
                    return;
                };
                new_mcp = bridge.attach(bridge.context, io, self.arena.allocator(), self.cwd, req.mcp_servers, self.elicitor()) catch |err| {
                    req.err = err;
                    return;
                };
                next_servers = cloneMcpServers(next_servers_arena.allocator(), req.mcp_servers) catch |err| {
                    req.err = err;
                    return;
                };
            }
            var visible: std.ArrayList(core.ToolDefinition) = .empty;
            for (self.heuristic_defs) |tool| if (config.enabled(tool.name)) visible.append(a, tool) catch |err| {
                req.err = err;
                return;
            };
            if (new_mcp) |m| {
                for (m.definitions) |tool| if (config.enabled(tool.name)) visible.append(a, tool) catch |err| {
                    req.err = err;
                    return;
                };
            }
            if (self.tools_enabled and config.enabled("execute") and self.thread.caps.catalog.code_prompt != null) {
                self.thread.replaceBindings(visible.items, &.{}) catch |err| {
                    req.err = err;
                    return;
                };
            }
            const old_mcp = self.mcp;
            self.mcp = new_mcp;
            new_mcp = null;
            self.mcp_servers_arena.deinit();
            self.mcp_servers_arena = next_servers_arena;
            self.mcp_servers = next_servers;
            keep_servers_arena = true;
            self.driver.external = if (self.heuristics_enabled or self.mcp != null) .{
                .context = self,
                .call = externalCall,
                .refresh = if (self.mcp != null and self.mcp.?.refresh_fn != null) externalRefresh else null,
            } else null;
            if (old_mcp) |m| m.deinit_fn(m.context);
        }

        // 3. Apply validated config patches silently (no config_option_update before response).
        if (req.patches.len != 0) {
            if (!active_turn) {
                self.flushInitialConfig() catch |err| {
                    req.err = err;
                    return;
                };
            }
            const saved_obs = self.driver.observer;
            self.driver.observer = null;
            defer self.driver.observer = saved_obs;
            for (req.patches) |patch| {
                if (active_turn) {
                    _ = self.driver.control(&self.thread, .{ .configure = patch }) catch |err| {
                        req.err = err;
                        return;
                    };
                } else {
                    self.driver.configure(&self.thread, patch) catch |err| {
                        req.err = err;
                        return;
                    };
                }
            }
            self.mailbox_lock.lockUncancelable(io);
            if (req.new_model) |m| {
                self.agent.opts.gpa.free(self.current_model);
                self.current_model = m;
                req.new_model = null;
            }
            if (req.new_reasoning) |r| {
                self.agent.opts.gpa.free(self.current_reasoning);
                self.current_reasoning = r;
                req.new_reasoning = null;
            }
            self.mailbox_lock.unlock(io);
        }

        // 4. Emit read-only replay history + replay_complete (never mutating self.calls).
        if (start_idx) |idx| {
            self.emitReplayFromIndex(a, idx) catch |err| {
                req.err = err;
                return;
            };
        }

        // 5. Emit current state_update snapshot BEFORE unblocking ResumeSessionResponse.
        if (self.waiting_action.load(.acquire)) {
            self.emitState(.requires_action);
        } else if (active_turn or self.running.load(.acquire)) {
            self.emitState(.running);
        } else {
            self.emitState(.{ .idle = .{} });
        }
    }

    fn finishWithError(self: *ManagedSession, err: anyerror) void {
        if (self.emitted_idle) return;
        self.emitted_idle = true;
        if (self.cancel_requested.load(.acquire) or err == error.TurnCancelled or err == error.Canceled) {
            self.emitState(.{ .idle = .{ .stop_reason = .cancelled } });
            return;
        }
        self.emitState(.{ .idle = .{
            .stop_reason = .@"error",
            .err = .{
                .code = protocol.ErrorCode.internal_error,
                .message = @errorName(err),
            },
        } });
    }

    fn controlsWait(ctx: *anyopaque, done: *const Io.Event) anyerror!?host.driver.Control {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        const io = self.agent.opts.io;
        while (!done.isSet()) {
            if (try self.pollControl()) |ctrl| return ctrl;
            self.wake.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(15) } }) catch |err| switch (err) {
                error.Timeout => {},
                else => return err,
            };
        }
        return null;
    }

    fn controlsPoll(ctx: *anyopaque) anyerror!?host.driver.Control {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        return self.pollControl();
    }

    fn pollControl(self: *ManagedSession) !?host.driver.Control {
        const io = self.agent.opts.io;
        while (true) {
            try self.mailbox_lock.lock(io);
            const maybe_cmd = self.popCommandLocked();
            if (maybe_cmd == null) self.wake.reset();
            self.mailbox_lock.unlock(io);
            const cmd = maybe_cmd orelse return null;
            switch (cmd) {
                .prompt => |p| {
                    self.savePreparedImages(p.images) catch |err| {
                        p.ctrl.err = err;
                        p.ctrl.done.set(io);
                        continue;
                    };
                    return .{ .prompt_request = p.ctrl };
                },
                .configure => |c| return .{ .configure_request = c },
                .resume_sync => |r| {
                    // Executed on the single owner worker thread while paused at controlsWait.
                    self.handleResumeSync(r, true);
                    continue;
                },
                .cancel => return .cancel,
                .stop => {
                    // Re-queue stop so sessionLoop exits cleanly after drive unwinds.
                    self.mailbox_lock.lockUncancelable(io);
                    self.mailbox.append(self.agent.opts.gpa, .stop) catch {};
                    self.mailbox_lock.unlock(io);
                    return .cancel;
                },
            }
        }
    }

    fn flushTitleIfDirty(self: *ManagedSession) void {
        const io = self.agent.opts.io;
        const gpa = self.agent.opts.gpa;
        self.mailbox_lock.lockUncancelable(io);
        if (!self.title_dirty or self.disk.pending != null) {
            self.mailbox_lock.unlock(io);
            return;
        }
        const copy = if (self.title) |t| gpa.dupe(u8, t) catch {
            self.mailbox_lock.unlock(io);
            return;
        } else null;
        self.title_dirty = false;
        self.mailbox_lock.unlock(io);
        if (copy) |title_bytes| {
            defer gpa.free(title_bytes);
            persistTitleFile(io, self.disk.dir, title_bytes) catch {};
        }
    }

    fn loadImage(ctx: *anyopaque, hex: Text) anyerror!Text {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        return self.disk.readAttachment(self.images_arena.allocator(), .image, hex);
    }

    fn controlsNotice(_: *anyopaque, _: Text) anyerror!void {}

    fn externalCall(ctx: *anyopaque, io: Io, a: Allocator, call: core.Invocation, timestamp: u64) anyerror!core.ToolResult {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        if (self.heuristics_enabled and std.mem.startsWith(u8, call.name, ext.heuristics.namespace ++ ".")) {
            return ext.heuristics.call(self.heuristics_store.interface(), io, a, call, timestamp);
        }
        if (self.mcp) |m| {
            return m.call_fn(m.context, io, a, call, timestamp);
        }
        return error.UnknownTool;
    }

    fn externalRefresh(ctx: *anyopaque) anyerror!void {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        if (self.mcp) |m| if (m.refresh_fn) |rf| try rf(m.context);
    }

    fn requiresPermission(name: Text) bool {
        if (eql(u8, name, "read") or eql(u8, name, "grep") or eql(u8, name, "glob")) return false;
        return true;
    }

    fn hasPolicyTool(list: []const []u8, name: Text) bool {
        for (list) |item| if (eql(u8, item, name)) return true;
        return false;
    }

    fn recordPolicyTool(self: *ManagedSession, list: *std.ArrayList([]u8), name: Text) void {
        const io = self.agent.opts.io;
        const gpa = self.agent.opts.gpa;
        self.policy_lock.lockUncancelable(io);
        defer self.policy_lock.unlock(io);
        if (hasPolicyTool(list.items, name)) return;
        const owned = gpa.dupe(u8, name) catch return;
        list.append(gpa, owned) catch gpa.free(owned);
    }

    fn beforeToolHook(ctx: *anyopaque, io: Io, a: Allocator, hook: core.Hook) anyerror!core.HookAction {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        if (!requiresPermission(hook.call.name)) return .{ .proceed = null };

        // Check remembered per-session decisions first.
        {
            self.policy_lock.lockUncancelable(io);
            defer self.policy_lock.unlock(io);
            if (hasPolicyTool(self.allow_always_tools.items, hook.call.name)) return .{ .proceed = null };
            if (hasPolicyTool(self.reject_always_tools.items, hook.call.name)) {
                return .{ .skip = "Permission denied by session policy." };
            }
        }

        if (self.cancel_requested.load(.acquire)) return error.Canceled;

        const tid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(hook.call.ticket.id)});
        const title = try std.fmt.allocPrint(a, "Allow {s}?", .{hook.call.name});
        const args_raw = std.json.Stringify.valueAlloc(a, hook.call.arguments, .{}) catch "";
        const description = if (args_raw.len <= 512) args_raw else truncateUtf8(a, args_raw, 512) catch "";

        const options = [_]protocol.PermissionOption{
            .{ .option_id = "allow_once", .name = "Allow once", .kind = "allow_once" },
            .{ .option_id = "allow_always", .name = "Always allow", .kind = "allow_always" },
            .{ .option_id = "reject_once", .name = "Reject once", .kind = "reject_once" },
            .{ .option_id = "reject_always", .name = "Always reject", .kind = "reject_always" },
        };
        const req: protocol.RequestPermissionRequest = .{
            .session_id = &self.id_hex,
            .title = title,
            .description = if (description.len != 0) description else null,
            .subject = .{ .tool_call = .{
                .tool_call_id = tid,
                .name = .{ .set = hook.call.name },
                .title = .{ .set = hook.call.name },
                .kind = .{ .set = classifyToolKind(hook.call.name) },
                .status = .{ .set = .pending },
                .raw_input = .{ .set = hook.call.arguments },
            } },
            .options = &options,
        };

        self.waiting_action.store(true, .release);
        defer self.waiting_action.store(false, .release);
        self.emitState(.requires_action);
        const result = self.agent.callClient(
            a,
            protocol.methods.session_request_permission,
            try req.toJson(a),
            &self.cancel_requested,
        ) catch |err| switch (err) {
            error.Canceled => return error.Canceled,
            else => {
                if (!self.cancel_requested.load(.acquire)) self.emitState(.running);
                return .{ .skip = "Permission request failed." };
            },
        };
        if (self.cancel_requested.load(.acquire)) return error.Canceled;
        self.emitState(.running);

        const resp = protocol.RequestPermissionResponse.fromJson(result) catch {
            return .{ .skip = "Invalid permission response." };
        };
        switch (resp.outcome) {
            .selected => |option_id| {
                if (eql(u8, option_id, "allow_once")) return .{ .proceed = null };
                if (eql(u8, option_id, "allow_always")) {
                    self.recordPolicyTool(&self.allow_always_tools, hook.call.name);
                    return .{ .proceed = null };
                }
                if (eql(u8, option_id, "reject_once")) return .{ .skip = "Permission denied by user." };
                if (eql(u8, option_id, "reject_always")) {
                    self.recordPolicyTool(&self.reject_always_tools, hook.call.name);
                    return .{ .skip = "Permission denied by user." };
                }
                return .{ .skip = "Unknown permission option." };
            },
            .cancelled => return .{ .skip = "Permission request cancelled." },
            .other => return .{ .skip = "Unsupported permission outcome." },
        }
    }

    fn askElicitation(ctx: *anyopaque, _: Io, a: Allocator, query: ElicitationQuery) anyerror!ElicitationAnswer {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        switch (query.mode) {
            .form => if (!self.agent.client_caps.elicitation_form) return .decline,
            .url => if (!self.agent.client_caps.elicitation_url) return .decline,
        }
        if (self.cancel_requested.load(.acquire)) return error.Canceled;

        const req: protocol.CreateElicitationRequest = switch (query.mode) {
            .form => |schema| .{
                .mode = "form",
                .message = query.message,
                .session_id = &self.id_hex,
                .tool_call_id = query.tool_call_id,
                .requested_schema = schema,
            },
            .url => |u| .{
                .mode = "url",
                .message = query.message,
                .session_id = &self.id_hex,
                .tool_call_id = query.tool_call_id,
                .url = u.url,
                .elicitation_id = u.elicitation_id,
            },
        };
        self.waiting_action.store(true, .release);
        defer self.waiting_action.store(false, .release);
        self.emitState(.requires_action);
        const result = self.agent.callClient(
            a,
            protocol.methods.elicitation_create,
            try req.toJson(a),
            &self.cancel_requested,
        ) catch |err| switch (err) {
            error.Canceled => return error.Canceled,
            else => {
                if (!self.cancel_requested.load(.acquire)) self.emitState(.running);
                return .decline;
            },
        };
        if (self.cancel_requested.load(.acquire)) return error.Canceled;
        self.emitState(.running);

        const resp = protocol.CreateElicitationResponse.fromJson(result) catch return .cancel;
        return switch (resp) {
            .accept => |content| .{ .accept = content },
            .decline => .decline,
            .cancel, .other => .cancel,
        };
    }

    fn completeElicitationUrl(ctx: *anyopaque, elicitation_id: Text) void {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        var scratch = std.heap.ArenaAllocator.init(self.agent.opts.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();
        const note: protocol.CompleteElicitationNotification = .{ .elicitation_id = elicitation_id };
        const params = note.toJson(sa) catch return;
        const wire = protocol.encodeNotification(sa, protocol.methods.elicitation_complete, params) catch return;
        self.agent.opts.transport.writeFrame(wire) catch {};
    }

    fn resolveProvider(ctx: *anyopaque, a: Allocator, ref: core.ModelRef) anyerror!core.Provider {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        if (self.agent.opts.provider_override) |override| {
            return override.resolve(override.context, a, ref);
        }
        const choice = try self.agent.opts.config.lookup(ref);
        const http = try a.create(host.HttpProvider);
        http.* = .{
            .client = self.agent.opts.http_client,
            .definition = choice.provider,
            .streaming = choice.streaming,
            .images = .{ .context = self, .load = loadImage },
        };
        const file: host.config.FileCredentials = .{
            .store = .{ .io = self.agent.opts.io, .dir = self.agent.opts.user_dir },
            .client = self.agent.opts.http_client,
        };
        http.credentials = try choice.resolveCredentials(a, null, file, self.agent.opts.environ_map);
        return http.interface();
    }

    fn selectModelNoop(_: *anyopaque, _: Text) anyerror!void {}

    fn observeEvent(ctx: *anyopaque, ev: core.Event) anyerror!void {
        const self: *ManagedSession = @ptrCast(@alignCast(ctx));
        var scratch = std.heap.ArenaAllocator.init(self.agent.opts.gpa);
        defer scratch.deinit();
        const a = scratch.allocator();

        switch (ev) {
            .turn_start => {
                if (!self.emitted_running) {
                    self.emitState(.running);
                    self.emitted_running = true;
                }
            },
            .message_update => |upd| {
                if (upd.delta.text.len == 0) return;
                const mid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(upd.id)});
                switch (upd.delta.part) {
                    .text, .refusal => {
                        if (upd.delta.part == .refusal) self.last_refusal = true;
                        self.emitUpdate(a, .{ .agent_message_chunk = .{
                            .message_id = mid,
                            .content = .{ .text = upd.delta.text },
                        } });
                    },
                    .reasoning, .summary => {
                        self.emitUpdate(a, .{ .agent_thought_chunk = .{
                            .message_id = mid,
                            .content = .{ .text = upd.delta.text },
                        } });
                    },
                    .arguments => {},
                }
            },
            .message_end => |end| {
                if (end.message == .assistant) {
                    self.rememberCalls(end.message.assistant.content);
                    if (end.message.assistant.stop_reason == .refusal) self.last_refusal = true;
                }
            },
            .committed => |batch| {
                self.updated_at_ms.store(nowMs(self.agent.opts.io), .release);
                if (self.disk.pending == null) {
                    self.published.store(true, .release);
                    self.flushTitleIfDirty();
                }
                for (batch.entries) |entry| {
                    try self.emitCommittedEntry(a, batch.entries, entry, false);
                }
                self.emitUsage(a);
            },
            .tool_start => |ticket| {
                const tid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(ticket.id)});
                const info = self.findCall(ticket.id);
                const tool_name = if (info) |c| c.name else "tool";
                const raw_input: protocol.Patch(V) = if (info) |c|
                    if (std.json.parseFromSliceLeaky(V, a, c.raw_input_json, .{})) |parsed| .{ .set = parsed } else |_| .omit
                else
                    .omit;
                self.emitUpdate(a, .{ .tool_call_update = .{
                    .tool_call_id = tid,
                    .name = .{ .set = tool_name },
                    .title = .{ .set = tool_name },
                    .kind = .{ .set = classifyToolKind(tool_name) },
                    .status = .{ .set = .in_progress },
                    .raw_input = raw_input,
                } });
            },
            .tool_update => |prog| {
                if (prog.output.len == 0) return;
                const tid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(prog.ticket.id)});
                self.emitUpdate(a, .{ .tool_call_content_chunk = .{
                    .tool_call_id = tid,
                    .content = .{ .content = .{ .text = prog.output } },
                } });
            },
            .compaction_start => |ticket| {
                self.current_compaction_id = ticket.id;
                const cid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(ticket.id)});
                self.emitUpdate(a, .{ .compaction_update = .{
                    .compaction_id = cid,
                    .status = .{ .set = .in_progress },
                } });
            },
            .compaction_end => |st| {
                const cid_num = if (self.current_compaction_id) |c| @backingInt(c) else 0;
                self.current_compaction_id = null;
                const cid = try std.fmt.allocPrint(a, "{d}", .{cid_num});
                const status: protocol.CompactionStatus = switch (st) {
                    .completed => .completed,
                    .cancelled => .cancelled,
                    .failed => .failed,
                };
                self.emitUpdate(a, .{ .compaction_update = .{
                    .compaction_id = cid,
                    .status = .{ .set = status },
                } });
            },
            .turn_end => |end| {
                self.clearRememberedCalls();
                if (!self.emitted_idle) {
                    self.emitted_idle = true;
                    const reason: protocol.StopReason = if (self.cancel_requested.load(.acquire) or end.status == .cancelled)
                        .cancelled
                    else if (end.status == .failed)
                        .@"error"
                    else if (self.last_refusal)
                        .refusal
                    else
                        .end_turn;
                    const rpc_err: ?protocol.RpcError = if (reason == .@"error") .{
                        .code = protocol.ErrorCode.internal_error,
                        .message = "Turn failed",
                    } else null;
                    self.emitState(.{ .idle = .{ .stop_reason = reason, .err = rpc_err } });
                }
            },
            else => {},
        }
    }

    fn emitCommittedEntry(self: *ManagedSession, a: Allocator, batch: []const core.Entry, entry: core.Entry, read_only: bool) !void {
        switch (entry.data) {
            .message => |m| switch (m) {
                .user => |u| {
                    // Do not emit unprocessed archived steering as an active message.
                    for (batch) |row| if (row.data == .turn_end) {
                        for (row.data.turn_end.unprocessed) |uid| if (uid == entry.id) return;
                    };
                    const mid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(entry.id)});
                    const blocks = try userContentToAcp(a, u.content);
                    if (blocks.len != 0) {
                        self.emitUpdate(a, .{ .user_message = .{ .message_id = mid, .content = blocks } });
                    }
                },
                .assistant => |asst| {
                    if (!read_only) {
                        self.rememberCalls(asst.content);
                        if (asst.stop_reason == .refusal) self.last_refusal = true;
                    }
                    const mid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(entry.id)});
                    var text_blocks: std.ArrayList(protocol.ContentBlock) = .empty;
                    for (asst.content) |part| switch (part) {
                        .text => |t| if (t.text.len != 0) try text_blocks.append(a, .{ .text = t.text }),
                        .reasoning => |r| if (r.text.len != 0) {
                            self.emitUpdate(a, .{ .agent_thought = .{
                                .message_id = mid,
                                .content = &.{.{ .text = r.text }},
                            } });
                        },
                        .tool_call => {},
                    };
                    if (text_blocks.items.len != 0) {
                        self.emitUpdate(a, .{ .agent_message = .{
                            .message_id = mid,
                            .content = text_blocks.items,
                        } });
                    }
                },
                .tool_result => |tr| {
                    const tid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(tr.call_id)});
                    const status: protocol.ToolCallStatus = switch (tr.status) {
                        .completed => .completed,
                        .cancelled => .cancelled,
                        .failed, .interrupted => .failed,
                    };
                    var content_items: std.ArrayList(protocol.ToolCallContent) = .empty;
                    for (tr.content) |part| switch (part) {
                        .text => |t| if (t.text.len != 0) try content_items.append(a, .{ .content = .{ .text = t.text } }),
                        .image => {},
                    };
                    self.emitUpdate(a, .{ .tool_call_update = .{
                        .tool_call_id = tid,
                        .name = .{ .set = tr.name },
                        .title = .{ .set = tr.name },
                        .kind = .{ .set = classifyToolKind(tr.name) },
                        .status = .{ .set = status },
                        .content = if (content_items.items.len != 0) .{ .set = content_items.items } else .omit,
                        .raw_output = if (tr.details) |d| .{ .set = d } else .omit,
                    } });
                },
                .system => {},
            },
            .compaction => |comp| {
                const cid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(entry.id)});
                self.emitUpdate(a, .{ .compaction_update = .{
                    .compaction_id = cid,
                    .status = .{ .set = .completed },
                    .summary = .{ .set = &.{.{ .text = comp.summary }} },
                } });
            },
            else => {},
        }
    }

    fn emitUsage(self: *ManagedSession, a: Allocator) void {
        const usage = self.thread.store.usage;
        const size: ?u64 = if (self.thread.settings.limits.context_window) |cw| cw else null;
        if (usage.total == null and size == null) return;
        const cost: ?protocol.Cost = if (usage.provider_usd) |c| .{ .amount = c, .currency = "USD" } else if (usage.estimated_usd) |c| .{ .amount = c, .currency = "USD" } else null;
        self.emitUpdate(a, .{ .usage_update = .{
            .used = usage.total,
            .size = size,
            .cost = cost,
        } });
    }

    fn emitState(self: *ManagedSession, st: protocol.StateUpdate) void {
        var scratch = std.heap.ArenaAllocator.init(self.agent.opts.gpa);
        defer scratch.deinit();
        self.emitUpdate(scratch.allocator(), .{ .state_update = st });
    }

    fn emitUpdate(self: *ManagedSession, a: Allocator, update: protocol.SessionUpdate) void {
        const notif: protocol.UpdateSessionNotification = .{
            .session_id = &self.id_hex,
            .update = update,
        };
        const params = notif.toJson(a) catch return;
        const wire = protocol.encodeNotification(a, protocol.methods.session_update, params) catch return;
        self.agent.opts.transport.writeFrame(wire) catch {};
    }

    fn buildConfigOptions(self: *ManagedSession, a: Allocator) ![]const protocol.SessionConfigOption {
        const cur_model, const cur_reasoning = blk: {
            try self.mailbox_lock.lock(self.agent.opts.io);
            defer self.mailbox_lock.unlock(self.agent.opts.io);
            break :blk .{ try a.dupe(u8, self.current_model), try a.dupe(u8, self.current_reasoning) };
        };
        return self.agent.buildConfigOptions(a, cur_model, cur_reasoning, self.tools_enabled);
    }

    fn findReplayStart(self: *const ManagedSession, rf: protocol.ReplayFrom) !usize {
        const entries = self.thread.history();
        return switch (rf) {
            .start => 0,
            .message => |target_id| blk: {
                const parsed = core.EntryId.parse(target_id) catch return error.InvalidParams;
                // ReplayFrom is inclusive per ACP v2: start at the cursor entry itself.
                for (entries, 0..) |entry, i| {
                    if (entry.id == parsed) break :blk i;
                }
                return error.InvalidParams;
            },
        };
    }

    fn emitReplayFromIndex(self: *ManagedSession, a: Allocator, start_idx: usize) !void {
        const entries = self.thread.history();
        for (entries[start_idx..]) |entry| {
            try self.emitCommittedEntry(a, entries, entry, true);
        }
        self.emitUpdate(a, .replay_complete);
    }
};

const PendingOutbound = struct {
    id: i64,
    done: Io.Event = .unset,
    response_bytes: ?[]u8 = null,
    err_code: ?i32 = null,
    err_message: ?[]u8 = null,
    closed: bool = false,
};

pub const Agent = struct {
    opts: Options,
    initialized: bool = false,
    client_caps: protocol.ClientCapabilities = .{},
    sessions: std.ArrayList(*ManagedSession) = .empty,
    outbound_lock: Io.Mutex = .init,
    outbound_closed: bool = false,
    next_outbound_id: i64 = 1,
    pending_outbound: std.ArrayList(*PendingOutbound) = .empty,

    pub fn init(opts: Options) Agent {
        return .{ .opts = opts };
    }

    fn closePendingOutbound(self: *Agent, send_cancels: bool) void {
        const io = self.opts.io;
        var cancel_ids: std.ArrayList(i64) = .empty;
        defer cancel_ids.deinit(self.opts.gpa);

        self.outbound_lock.lockUncancelable(io);
        self.outbound_closed = true;
        for (self.pending_outbound.items) |slot| {
            // Preserve any response or error already delivered before EOF.
            if (slot.response_bytes == null and slot.err_code == null) {
                if (send_cancels) cancel_ids.append(self.opts.gpa, slot.id) catch {};
                slot.closed = true;
                slot.done.set(io);
            }
        }
        self.outbound_lock.unlock(io);

        if (send_cancels) {
            for (cancel_ids.items) |rid| self.sendClientCancel(rid);
        }
    }

    fn stopAllSessions(self: *Agent) void {
        for (self.sessions.items) |s| s.stopAndDestroy();
        self.sessions.clearRetainingCapacity();
    }

    pub fn deinit(self: *Agent) void {
        self.closePendingOutbound(false);
        self.stopAllSessions();
        self.sessions.deinit(self.opts.gpa);
        self.pending_outbound.deinit(self.opts.gpa);
    }

    /// Runs the JSON-RPC 2.0 request/notification loop until transport EOF.
    pub fn serve(self: *Agent) !void {
        defer {
            // Notify the peer of cancelled in-flight reverse requests before closing stdout,
            // and wake blocked reverse RPC callers before joining session workers.
            self.closePendingOutbound(true);
            self.stopAllSessions();
            self.opts.transport.close();
        }
        var arena = std.heap.ArenaAllocator.init(self.opts.gpa);
        defer arena.deinit();

        while (true) {
            _ = arena.reset(.{ .retain_with_limit = 65536 });
            const a = arena.allocator();
            const raw = self.opts.transport.readFrame(a) catch |err| switch (err) {
                error.FrameTooLarge, error.InvalidUtf8, error.InvalidFrame => {
                    try self.sendError(a, null, .{ .code = protocol.ErrorCode.parse_error, .message = "Malformed NDJSON frame" });
                    continue;
                },
                else => return err,
            } orelse break;

            const msg = protocol.decodeMessage(a, raw) catch |err| {
                const code: i32 = if (err == error.ParseError) protocol.ErrorCode.parse_error else protocol.ErrorCode.invalid_request;
                try self.sendError(a, null, .{ .code = code, .message = if (err == error.ParseError) "Parse error" else "Invalid JSON-RPC request" });
                continue;
            };

            switch (msg) {
                .request => |req| self.handleRequest(a, req.id, req.method, req.params) catch |err| {
                    try self.sendError(a, req.id, .{ .code = protocol.ErrorCode.internal_error, .message = @errorName(err) });
                },
                .notification => |note| {
                    // Notifications NEVER receive a response.
                    self.handleNotification(note.method, note.params);
                },
                .response => |resp| {
                    if (resp.id == .integer) self.deliverOutboundResponse(resp.id.integer, resp.result);
                },
                .err => |err_msg| {
                    if (err_msg.id) |rid| if (rid == .integer) {
                        self.deliverOutboundError(rid.integer, err_msg.@"error");
                    };
                },
            }
        }
    }

    fn deliverOutboundResponse(self: *Agent, id: i64, result: V) void {
        const io = self.opts.io;
        const gpa = self.opts.gpa;
        const encoded: ?[]u8 = std.json.Stringify.valueAlloc(gpa, result, .{}) catch null;
        self.outbound_lock.lockUncancelable(io);
        defer self.outbound_lock.unlock(io);
        for (self.pending_outbound.items) |slot| {
            if (slot.id == id) {
                if (encoded) |bytes| {
                    if (slot.response_bytes) |old| gpa.free(old);
                    slot.response_bytes = bytes;
                } else {
                    slot.err_code = protocol.ErrorCode.internal_error;
                }
                slot.done.set(io);
                return;
            }
        }
        if (encoded) |bytes| gpa.free(bytes);
    }

    fn deliverOutboundError(self: *Agent, id: i64, err_obj: protocol.RpcError) void {
        const io = self.opts.io;
        const gpa = self.opts.gpa;
        const owned_msg = gpa.dupe(u8, err_obj.message) catch null;
        self.outbound_lock.lockUncancelable(io);
        defer self.outbound_lock.unlock(io);
        for (self.pending_outbound.items) |slot| {
            if (slot.id == id) {
                slot.err_code = err_obj.code;
                if (slot.err_message) |old| gpa.free(old);
                slot.err_message = owned_msg;
                slot.done.set(io);
                return;
            }
        }
        if (owned_msg) |m| gpa.free(m);
    }

    fn removeOutboundLocked(self: *Agent, slot: *PendingOutbound) void {
        for (self.pending_outbound.items, 0..) |item, i| {
            if (item == slot) {
                _ = self.pending_outbound.swapRemove(i);
                return;
            }
        }
    }

    pub fn sendClientCancel(self: *Agent, req_id: i64) void {
        const io = self.opts.io;
        const prev = io.swapCancelProtection(.blocked);
        defer _ = io.swapCancelProtection(prev);
        var scratch = std.heap.ArenaAllocator.init(self.opts.gpa);
        defer scratch.deinit();
        const sa = scratch.allocator();
        const note: protocol.CancelRequestNotification = .{ .request_id = .{ .integer = req_id } };
        const params = note.toJson(sa) catch return;
        const wire = protocol.encodeNotification(sa, protocol.methods.cancel_request, params) catch return;
        self.opts.transport.writeFrame(wire) catch {};
    }

    /// Sends a reverse JSON-RPC request from Agent to Client and waits for a
    /// response, cancellation, or transport disconnect.
    pub fn callClient(
        self: *Agent,
        a: Allocator,
        method: Text,
        params: V,
        cancel_flag: ?*const std.atomic.Value(bool),
    ) !V {
        const io = self.opts.io;
        const gpa = self.opts.gpa;
        var slot: PendingOutbound = .{ .id = 0 };
        {
            self.outbound_lock.lockUncancelable(io);
            defer self.outbound_lock.unlock(io);
            if (self.outbound_closed) return error.Disconnected;
            slot.id = self.next_outbound_id;
            self.next_outbound_id += 1;
            try self.pending_outbound.append(gpa, &slot);
        }
        defer {
            self.outbound_lock.lockUncancelable(io);
            self.removeOutboundLocked(&slot);
            const resp_bytes = slot.response_bytes;
            const err_msg = slot.err_message;
            slot.response_bytes = null;
            slot.err_message = null;
            self.outbound_lock.unlock(io);
            if (resp_bytes) |b| gpa.free(b);
            if (err_msg) |m| gpa.free(m);
        }

        {
            var scratch = std.heap.ArenaAllocator.init(gpa);
            defer scratch.deinit();
            const wire = try protocol.encodeRequest(scratch.allocator(), .{ .integer = slot.id }, method, params);
            try self.opts.transport.writeFrame(wire);
        }

        while (!slot.done.isSet()) {
            if (cancel_flag) |cf| if (cf.load(.acquire)) {
                self.sendClientCancel(slot.id);
                return error.Canceled;
            };
            slot.done.waitTimeout(io, .{ .duration = .{ .clock = .awake, .raw = .fromMilliseconds(15) } }) catch |err| switch (err) {
                error.Timeout => continue,
                error.Canceled => {
                    self.sendClientCancel(slot.id);
                    return error.Canceled;
                },
            };
        }

        // Snapshot result safely under lock; prioritize delivered reply/error over EOF.
        var err_code: ?i32 = null;
        var resp_copy: ?[]u8 = null;
        var closed = false;
        {
            self.outbound_lock.lockUncancelable(io);
            defer self.outbound_lock.unlock(io);
            err_code = slot.err_code;
            closed = slot.closed;
            if (slot.response_bytes) |b| {
                resp_copy = try a.dupe(u8, b);
            }
        }
        if (err_code != null) return error.ClientRpcError;
        if (resp_copy) |bytes| {
            return std.json.parseFromSliceLeaky(V, a, bytes, .{ .allocate = .alloc_always });
        }
        if (closed) return error.Disconnected;
        return error.Disconnected;
    }

    fn handleNotification(self: *Agent, method: Text, params: ?V) void {
        if (eql(u8, method, protocol.methods.session_cancel)) {
            const p = params orelse return;
            const parsed = protocol.SessionIdParam.fromJson(p) catch return;
            const session = self.findSession(parsed.session_id) orelse return;
            session.cancel_requested.store(true, .release);
            session.pushCommand(.cancel) catch {};
        } else if (eql(u8, method, protocol.methods.cancel_request)) {
            // In-flight RPCs are non-blocking or short-lived; accept cleanly per spec.
            const p = params orelse return;
            _ = protocol.CancelRequestNotification.fromJson(p) catch {};
        }
    }

    fn handleRequest(self: *Agent, a: Allocator, id: protocol.RequestId, method: Text, params: ?V) !void {
        if (eql(u8, method, protocol.methods.initialize)) {
            const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing initialize params" });
            const req = protocol.InitializeRequest.fromJson(p) catch {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid initialize params" });
            };
            if (req.protocol_version != protocol.protocol_version) {
                return self.sendError(a, id, try protocol.RpcError.unsupportedVersion(a, req.protocol_version));
            }
            self.initialized = true;
            self.client_caps = req.capabilities;
            const auth_methods = try self.collectAuthMethods(a);
            const resp: protocol.InitializeResponse = .{
                .protocol_version = protocol.protocol_version,
                .info = .{ .name = "octoii", .version = "0.1.0-dev", .title = "Octoii" },
                .capabilities = .{
                    .session = .{
                        .prompt = .{ .image = true },
                        .delete = true,
                        .options = true,
                        .title = true,
                        .mcp = if (self.opts.mcp_bridge != null) .{ .stdio = true, .http = true } else null,
                    },
                    .auth = .{ .status = true },
                },
                .auth_methods = auth_methods,
            };
            return self.sendResponse(a, id, try resp.toJson(a));
        }

        if (!self.initialized) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_request, .message = "Session not initialized; call initialize first" });
        }

        if (eql(u8, method, protocol.methods.session_new)) return self.handleSessionNew(a, id, params);
        if (eql(u8, method, protocol.methods.session_resume)) return self.handleSessionResume(a, id, params);
        if (eql(u8, method, protocol.methods.session_list)) return self.handleSessionList(a, id, params);
        if (eql(u8, method, protocol.methods.session_close)) return self.handleSessionClose(a, id, params);
        if (eql(u8, method, protocol.methods.session_delete)) return self.handleSessionDelete(a, id, params);
        if (eql(u8, method, protocol.methods.session_options)) return self.handleSessionOptions(a, id, params);
        if (eql(u8, method, protocol.methods.session_set_config_option)) return self.handleSetConfigOption(a, id, params);
        if (eql(u8, method, protocol.methods.session_set_title)) return self.handleSetTitle(a, id, params);
        if (eql(u8, method, protocol.methods.session_prompt)) return self.handlePrompt(a, id, params);
        if (eql(u8, method, protocol.methods.tool_call_cancel)) return self.handleToolCallCancel(a, id, params);
        if (eql(u8, method, protocol.methods.auth_status)) return self.handleAuthStatus(a, id, params);
        if (eql(u8, method, protocol.methods.auth_login)) return self.handleAuthLogin(a, id, params);
        if (eql(u8, method, protocol.methods.auth_logout)) return self.handleAuthLogout(a, id, params);

        return self.sendError(a, id, .{ .code = protocol.ErrorCode.method_not_found, .message = "Method not found" });
    }

    fn validateDirectory(self: *Agent, a: Allocator, cwd: Text) !Text {
        if (!std.fs.path.isAbsolute(cwd)) return error.InvalidCwd;
        var dir = Dir.openDirAbsolute(self.opts.io, cwd, .{}) catch return error.InvalidCwd;
        defer dir.close(self.opts.io);
        return dir.realPathFileAlloc(self.opts.io, ".", a) catch return error.InvalidCwd;
    }

    /// Processes `session/new` or `session/resume` initial `configOptions` per ACP v2:
    /// malformed/duplicate/unsupported-type entries are already rejected with -32602 by
    /// `protocol.decodeInitialConfigOptions`; valid entries are evaluated strictly in
    /// array order against the session's active option state "at that point", ignoring
    /// unknown `configId`s, mismatched value types, or values not accepted at that point.
    fn lookupModel(config: host.config.Config, spec: ?Text) !host.config.Choice {
        const raw = spec orelse config.selected orelse return error.ModelRequired;
        const ref = try core.ModelRef.parse(raw);
        return config.lookup(ref);
    }

    fn replaceOwned(gpa: Allocator, slot: *?[]u8, next: []u8) void {
        if (slot.*) |old| gpa.free(old);
        slot.* = next;
    }

    fn resolveInitialConfig(
        self: *Agent,
        a: Allocator,
        opts: []const protocol.InitialConfigOption,
        required_tools: ?bool,
        base_model: ?Text,
        base_reasoning: ?Text,
    ) !struct {
        model: ?Text = null,
        reasoning: ?Text = null,
        patches: []const core.ConfigPatch = &.{},
        new_model: ?[]u8 = null,
        new_reasoning: ?[]u8 = null,
    } {
        var active_choice: ?host.config.Choice = lookupModel(self.opts.config, base_model orelse self.opts.model_override) catch null;
        var active_reasoning: Text = base_reasoning orelse "default";

        var model_sel: ?Text = null;
        var reasoning_sel: ?Text = null;
        var patches: std.ArrayList(core.ConfigPatch) = .empty;
        var new_model: ?[]u8 = null;
        errdefer if (new_model) |m| self.opts.gpa.free(m);
        var new_reasoning: ?[]u8 = null;
        errdefer if (new_reasoning) |r| self.opts.gpa.free(r);

        for (opts) |opt| {
            // Our supported options are all `select` (value type "id"); ignore other valid types (e.g. boolean).
            if (opt.value != .id) continue;
            const value = opt.value.id;
            if (eql(u8, opt.config_id, "model")) {
                const choice = lookupModel(self.opts.config, value) catch continue;
                if (required_tools) |rt| {
                    if (choice.def.tools != rt) continue;
                }
                const inherited_r = if (choice.supportsReasoning()) self.opts.config.reasoning else null;
                const binding = try makeModelBinding(a, self.opts.http_client, choice, inherited_r);
                var patch: core.ConfigPatch = .{
                    .timestamp = nowMs(self.opts.io),
                    .binding = binding,
                };
                const next_model = try std.fmt.allocPrint(self.opts.gpa, "{s}/{s}", .{ choice.ref.provider, choice.ref.id });
                replaceOwned(self.opts.gpa, &new_model, next_model);
                active_choice = choice;
                model_sel = value;

                if (!choice.supportsReasoning() and !eql(u8, active_reasoning, "default")) {
                    const next_reasoning = try self.opts.gpa.dupe(u8, "default");
                    replaceOwned(self.opts.gpa, &new_reasoning, next_reasoning);
                    patch.reasoning = null;
                    patch.clear = &.{.reasoning};
                    active_reasoning = "default";
                    reasoning_sel = "default";
                }
                try patches.append(a, patch);
            } else if (eql(u8, opt.config_id, "thought_level")) {
                if (eql(u8, value, "default")) {
                    const next_reasoning = try self.opts.gpa.dupe(u8, "default");
                    replaceOwned(self.opts.gpa, &new_reasoning, next_reasoning);
                    active_reasoning = "default";
                    reasoning_sel = "default";
                    try patches.append(a, .{
                        .timestamp = nowMs(self.opts.io),
                        .reasoning = null,
                        .clear = &.{.reasoning},
                    });
                } else {
                    const level = std.meta.stringToEnum(core.Reasoning, value) orelse continue;
                    // Evaluate compatibility against the active model AT THIS POINT in the array.
                    const choice = active_choice orelse continue;
                    if (!choice.supportsReasoning()) continue;
                    const next_reasoning = try self.opts.gpa.dupe(u8, value);
                    replaceOwned(self.opts.gpa, &new_reasoning, next_reasoning);
                    active_reasoning = value;
                    reasoning_sel = value;
                    try patches.append(a, .{
                        .timestamp = nowMs(self.opts.io),
                        .reasoning = level,
                    });
                }
            } else {
                // Unknown configId in session setup is ignored per ACP v2 spec.
                continue;
            }
        }

        if (active_choice == null) return error.ModelRequired;

        return .{
            .model = model_sel,
            .reasoning = reasoning_sel,
            .patches = patches.items,
            .new_model = new_model,
            .new_reasoning = new_reasoning,
        };
    }

    fn handleSessionNew(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.NewSessionRequest.fromJson(a, p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/new params" });
        };
        const resolved_cwd = self.validateDirectory(a, req.cwd) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "cwd must be an existing absolute directory" });
        };
        if (req.mcp_servers.len != 0 and self.opts.mcp_bridge == null) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "MCP servers are not supported" });
        }
        const initial = try self.resolveInitialConfig(a, req.config_options, null, null, null);
        defer {
            if (initial.new_model) |m| self.opts.gpa.free(m);
            if (initial.new_reasoning) |r| self.opts.gpa.free(r);
        }

        const tid = newThreadId(self.opts.io);
        const session = ManagedSession.create(self, tid, resolved_cwd, false, initial.model, initial.reasoning, req.mcp_servers) catch |err| switch (err) {
            error.InvalidMcpConfig, error.McpUnsupported => return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = @errorName(err) }),
            else => return err,
        };
        errdefer session.stopAndDestroy();
        try session.startWorker();

        const config_opts = try session.buildConfigOptions(a);
        const resp: protocol.NewSessionResponse = .{
            .session_id = &session.id_hex,
            .config_options = config_opts,
        };
        const payload = try resp.toJson(a);
        try self.sessions.append(self.opts.gpa, session);
        errdefer _ = self.detachSession(&session.id_hex);
        return self.sendResponse(a, id, payload);
    }

    fn hasPersistedState(self: *Agent, tid: core.ThreadId) enum { ready, busy, missing } {
        const hex = tid.hex();
        if (self.opts.threads_dir.openDir(self.opts.io, &hex, .{ .follow_symlinks = false })) |dir| {
            defer dir.close(self.opts.io);
            if (dir.statFile(self.opts.io, "state.json", .{ .follow_symlinks = false })) |st| {
                return if (st.kind == .file) .ready else .missing;
            } else |_| return .missing;
        } else |_| {
            const pending_name = pendingDirName(tid);
            if (self.opts.threads_dir.statFile(self.opts.io, &pending_name, .{ .follow_symlinks = false })) |_| {
                return .busy;
            } else |_| return .missing;
        }
    }

    fn hasRecoveryWork(out: []const core.Output, th: *const core.Thread) bool {
        if (th.status() != .idle) return true;
        for (out) |item| if (item == .effect) return true;
        return false;
    }

    fn handleSessionResume(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.ResumeSessionRequest.fromJson(a, p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/resume params" });
        };
        const resolved_cwd = self.validateDirectory(a, req.cwd) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "cwd must be an existing absolute directory" });
        };
        if (req.mcp_servers.len != 0 and self.opts.mcp_bridge == null) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "MCP servers are not supported" });
        }
        const tid = core.ThreadId.parse(req.session_id) catch {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        };

        // Case 1: Session is already active in this Agent process — route exclusively through its owner worker.
        if (self.findSession(req.session_id)) |s| {
            const base_model, const base_reasoning = blk: {
                s.mailbox_lock.lockUncancelable(self.opts.io);
                defer s.mailbox_lock.unlock(self.opts.io);
                break :blk .{ try a.dupe(u8, s.current_model), try a.dupe(u8, s.current_reasoning) };
            };
            var cfg = try self.resolveInitialConfig(a, req.config_options, s.tools_enabled, base_model, base_reasoning);
            defer {
                if (cfg.new_model) |m| self.opts.gpa.free(m);
                if (cfg.new_reasoning) |r| self.opts.gpa.free(r);
            }
            var done: Io.Event = .unset;
            var cmd: ResumeCommand = .{
                .replay_from = req.replay_from,
                .patches = cfg.patches,
                .new_model = cfg.new_model,
                .new_reasoning = cfg.new_reasoning,
                .mcp_servers = req.mcp_servers,
                .done = &done,
            };
            cfg.new_model = null;
            cfg.new_reasoning = null;
            defer {
                if (cmd.new_model) |m| self.opts.gpa.free(m);
                if (cmd.new_reasoning) |r| self.opts.gpa.free(r);
            }
            try s.pushCommand(.{ .resume_sync = &cmd });
            done.waitUncancelable(self.opts.io);
            if (cmd.err) |err| {
                const code = if (err == error.InvalidParams or err == error.InvalidMcpConfig or err == error.McpUnsupported)
                    protocol.ErrorCode.invalid_params
                else
                    protocol.ErrorCode.internal_error;
                const msg = if (err == error.InvalidParams) "Invalid replayFrom cursor" else @errorName(err);
                return self.sendError(a, id, .{ .code = code, .message = msg });
            }
            const resp: protocol.ResumeSessionResponse = .{
                .config_options = try s.buildConfigOptions(a),
            };
            return self.sendResponse(a, id, try resp.toJson(a));
        }

        // Case 2: Newly opening a persisted session from DiskStore.
        // Verify state.json exists BEFORE DiskStore.open (which would create an empty dir).
        switch (self.hasPersistedState(tid)) {
            .missing => return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id)),
            .busy => return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Session is busy in another process" }),
            .ready => {},
        }

        const opened = ManagedSession.create(self, tid, resolved_cwd, true, null, null, req.mcp_servers) catch |err| switch (err) {
            error.FileNotFound, error.NotDir => return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id)),
            error.WriterBusy => return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Session is currently active in another process" }),
            error.InvalidMcpConfig, error.McpUnsupported => return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = @errorName(err) }),
            else => return err,
        };
        var keep_opened = false;
        defer if (!keep_opened) opened.stopAndDestroy();

        // Load ONLY persisted state & history (zero model/tool/commit side effects!).
        // Use restoreWithNext so a crashed turn validates against its frozen execution binding
        // while keeping the saved config preference for subsequent logical requests.
        const load_out = try opened.thread.restoreWithNext(nowMs(self.opts.io), opened.next_binding);
        const post_load = try opened.driver.loadOnly(&opened.thread, load_out);

        // Validate replayFrom BEFORE emitting anything or executing recovery!
        const start_idx: ?usize = if (req.replay_from) |rf|
            opened.findReplayStart(rf) catch {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid replayFrom cursor" });
            }
        else
            null;

        var cfg = try self.resolveInitialConfig(a, req.config_options, opened.tools_enabled, opened.current_model, opened.current_reasoning);
        defer {
            if (cfg.new_model) |m| self.opts.gpa.free(m);
            if (cfg.new_reasoning) |r| self.opts.gpa.free(r);
        }

        // Combine any capability-downgrade reasoning cleanup with requested configOptions.
        var resume_patches: std.ArrayList(core.ConfigPatch) = .empty;
        if (opened.stale_reasoning_clear) {
            try resume_patches.append(a, .{
                .timestamp = nowMs(self.opts.io),
                .reasoning = null,
                .clear = &.{.reasoning},
            });
        }
        for (cfg.patches) |patch| try resume_patches.append(a, patch);

        // When resuming an interrupted turn that also needs config updates or stale-reasoning
        // reconciliation, settle any pending recovery `.commit` first so `Thread.exchange == .none`
        // before applying `.configure`, and snapshot the post-commit recovery effects so subsequent
        // `.configure` calls neither lose nor replay them.
        var recovery_out: []const core.Output = post_load;
        var settled_storage = false;
        if (hasRecoveryWork(recovery_out, &opened.thread) and resume_patches.items.len != 0) {
            recovery_out = try opened.driver.settleStorage(&opened.thread, recovery_out);
            settled_storage = true;
        }
        const needs_recovery = hasRecoveryWork(recovery_out, &opened.thread);
        const saved_post_load: ?[]const core.Output = if (needs_recovery) blk: {
            if (settled_storage and start_idx != null) {
                var filtered: std.ArrayList(core.Output) = .empty;
                for (recovery_out) |item| {
                    if (item == .event and item.event == .committed) continue;
                    try filtered.append(a, item);
                }
                break :blk try host.driver.cloneOutputs(opened.arena.allocator(), filtered.items);
            }
            break :blk try host.driver.cloneOutputs(opened.arena.allocator(), recovery_out);
        } else null;

        // Per ACP v2, apply configOptions (and stale-reasoning reconciliation) BEFORE emitting
        // any history replay or state_update notifications, while preserving frozen recovery bindings.
        if (resume_patches.items.len != 0) {
            const saved_obs = opened.driver.observer;
            opened.driver.observer = null;
            defer opened.driver.observer = saved_obs;
            for (resume_patches.items) |patch| {
                if (needs_recovery) {
                    _ = try opened.driver.control(&opened.thread, .{ .configure = patch });
                } else {
                    try opened.driver.configure(&opened.thread, patch);
                }
            }
            if (cfg.new_model) |m| {
                self.opts.gpa.free(opened.current_model);
                opened.current_model = m;
                cfg.new_model = null;
            }
            if (cfg.new_reasoning) |r| {
                self.opts.gpa.free(opened.current_reasoning);
                opened.current_reasoning = r;
                cfg.new_reasoning = null;
            }
        }

        const resp_payload = try (protocol.ResumeSessionResponse{
            .config_options = try opened.buildConfigOptions(a),
        }).toJson(a);

        // Emit read-only history replay + replay_complete + state_update BEFORE response and worker start.
        if (start_idx) |idx| {
            try opened.emitReplayFromIndex(a, idx);
        }
        if (saved_post_load) |recovery| {
            opened.pending_recovery = recovery;
            opened.running.store(true, .release);
            opened.emitState(.running);
        } else {
            opened.emitState(.{ .idle = .{} });
        }

        try opened.startWorker();

        try self.sessions.append(self.opts.gpa, opened);
        keep_opened = true;
        errdefer {
            _ = self.detachSession(&opened.id_hex);
            opened.stopAndDestroy();
        }
        return self.sendResponse(a, id, resp_payload);
    }

    fn handleSessionList(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const req = protocol.ListSessionsRequest.fromJson(params) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/list params" });
        };
        const filter_cwd: ?Text = if (req.cwd) |c| blk: {
            if (!std.fs.path.isAbsolute(c)) {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "cwd must be an absolute path" });
            }
            break :blk self.validateDirectory(a, c) catch c;
        } else null;

        const EntryRow = struct {
            id_hex: [32]u8,
            cwd: Text,
            title: ?Text,
            updated_ms: u64,
            fn newer(_: void, l: @This(), r: @This()) bool {
                if (l.updated_ms == r.updated_ms) return std.mem.order(u8, &l.id_hex, &r.id_hex) == .gt;
                return l.updated_ms > r.updated_ms;
            }
        };

        var rows: std.ArrayList(EntryRow) = .empty;
        // 1. Include open in-memory sessions first (covers unpublished new sessions too).
        for (self.sessions.items) |s| {
            if (filter_cwd) |fc| if (!eql(u8, s.cwd, fc)) continue;
            const title_copy: ?Text = blk: {
                s.mailbox_lock.lockUncancelable(self.opts.io);
                defer s.mailbox_lock.unlock(self.opts.io);
                break :blk if (s.title) |t| try a.dupe(u8, t) else null;
            };
            try rows.append(a, .{
                .id_hex = s.id_hex,
                .cwd = try a.dupe(u8, s.cwd),
                .title = title_copy,
                .updated_ms = s.updated_at_ms.load(.acquire),
            });
        }

        // 2. Scan persisted threads directory.
        var iter = self.opts.threads_dir.iterate();
        while (try iter.next(self.opts.io)) |entry| {
            if (entry.kind != .directory) continue;
            const tid = core.ThreadId.parse(entry.name) catch continue;
            const hex = tid.hex();
            var already = false;
            for (rows.items) |r| if (eql(u8, &r.id_hex, &hex)) {
                already = true;
                break;
            };
            if (already) continue;

            const folder = self.opts.threads_dir.openDir(self.opts.io, &hex, .{ .follow_symlinks = false }) catch continue;
            defer folder.close(self.opts.io);
            const ws = host.config.readOptional(a, self.opts.io, folder, "workspace") catch "";
            if (ws.len == 0) continue;
            if (filter_cwd) |fc| if (!eql(u8, ws, fc)) continue;
            const state_bytes = folder.readFileAlloc(self.opts.io, "state.json", a, .limited(6 * 1024 * 1024)) catch continue;
            const saved_state = core.decodeState(a, state_bytes) catch continue;
            if (saved_state.id != tid) continue;
            const title_raw = host.config.readOptional(a, self.opts.io, folder, "title") catch "";
            try rows.append(a, .{
                .id_hex = hex,
                .cwd = ws,
                .title = if (title_raw.len != 0) title_raw else null,
                .updated_ms = saved_state.updated_at,
            });
        }

        std.mem.sort(EntryRow, rows.items, {}, EntryRow.newer);
        var infos: std.ArrayList(protocol.SessionInfo) = .empty;
        for (rows.items) |r| {
            var ts_buf: [32]u8 = undefined;
            const updated_str = try a.dupe(u8, protocol.formatRfc3339(&ts_buf, r.updated_ms));
            try infos.append(a, .{
                .session_id = try a.dupe(u8, &r.id_hex),
                .cwd = r.cwd,
                .title = r.title,
                .updated_at = updated_str,
            });
        }
        const resp: protocol.ListSessionsResponse = .{ .sessions = infos.items };
        return self.sendResponse(a, id, try resp.toJson(a));
    }

    fn handleSessionClose(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.SessionIdParam.fromJson(p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/close params" });
        };
        const session = self.detachSession(req.session_id) orelse {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        };
        session.stopAndDestroy();
        return self.sendResponse(a, id, .{ .object = .empty });
    }

    fn handleSessionDelete(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.SessionIdParam.fromJson(p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/delete params" });
        };
        const tid = core.ThreadId.parse(req.session_id) catch {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        };
        var existed = false;
        if (self.detachSession(req.session_id)) |session| {
            existed = true;
            session.stopAndDestroy();
        }
        const hex = tid.hex();
        if (!existed) {
            const pending_name = pendingDirName(tid);
            if (self.opts.threads_dir.statFile(self.opts.io, &pending_name, .{ .follow_symlinks = false })) |_| {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Session is currently active in another process" });
            } else |_| {}
        }
        if (self.opts.threads_dir.openDir(self.opts.io, &hex, .{ .follow_symlinks = false })) |dir| {
            defer dir.close(self.opts.io);
            // Acquire the same exclusive writer.lock lease used by DiskStore before deleting.
            const lock = dir.createFile(self.opts.io, "writer.lock", .{
                .read = true,
                .truncate = false,
                .lock = .exclusive,
                .lock_nonblocking = true,
            }) catch |err| switch (err) {
                error.WouldBlock => return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Session is currently active in another process" }),
                else => return err,
            };
            defer lock.close(self.opts.io);
            const held = try lock.stat(self.opts.io);
            const named = try dir.statFile(self.opts.io, "writer.lock", .{ .follow_symlinks = false });
            if (held.kind != .file or held.nlink != 1 or named.kind != .file or named.inode != held.inode) {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Unsafe session lock state" });
            }
            existed = true;
            var del_buf: [64]u8 = undefined;
            const del_name = std.fmt.bufPrint(&del_buf, ".deleting-{s}", .{&hex}) catch unreachable;
            self.opts.threads_dir.deleteTree(self.opts.io, del_name) catch {};
            try self.opts.threads_dir.rename(&hex, self.opts.threads_dir, del_name, self.opts.io);
            try self.opts.threads_dir.deleteTree(self.opts.io, del_name);
        } else |err| switch (err) {
            error.FileNotFound, error.NotDir => {},
            else => return err,
        }
        if (!existed) {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        }
        return self.sendResponse(a, id, .{ .object = .empty });
    }

    fn handleSessionOptions(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.SessionOptionsRequest.fromJson(p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/options params" });
        };
        _ = self.validateDirectory(a, req.cwd) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "cwd must be an existing absolute directory" });
        };
        const options = if (req.session_id) |sid| blk: {
            if (self.findSession(sid)) |session| {
                break :blk try session.buildConfigOptions(a);
            }
            // Read-only lookup for closed persisted sessions without opening or locking DiskStore.
            const tid = core.ThreadId.parse(sid) catch {
                return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, sid));
            };
            const hex = tid.hex();
            const folder = self.opts.threads_dir.openDir(self.opts.io, &hex, .{ .follow_symlinks = false }) catch {
                return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, sid));
            };
            defer folder.close(self.opts.io);
            const state_bytes = folder.readFileAlloc(self.opts.io, "state.json", a, .limited(6 * 1024 * 1024)) catch {
                return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, sid));
            };
            const saved_state = core.decodeState(a, state_bytes) catch {
                return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, sid));
            };
            if (saved_state.id != tid) {
                return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, sid));
            }
            const selected = if (saved_state.config.model) |ref|
                self.opts.config.lookup(ref) catch (lookupModel(self.opts.config, self.opts.model_override) catch return error.ModelRequired)
            else
                lookupModel(self.opts.config, self.opts.model_override) catch return error.ModelRequired;
            const cur_model = try std.fmt.allocPrint(a, "{s}/{s}", .{ selected.ref.provider, selected.ref.id });
            const cur_reasoning: Text = if (selected.supportsReasoning())
                (if (saved_state.config.reasoning) |r| @tagName(r) else "default")
            else
                "default";
            break :blk try self.buildConfigOptions(a, cur_model, cur_reasoning, selected.def.tools);
        } else blk: {
            const default_choice = lookupModel(self.opts.config, self.opts.model_override) catch
                (if (self.opts.config.choices.len != 0) self.opts.config.choices[0] else return error.ModelRequired);
            const cur_model = try std.fmt.allocPrint(a, "{s}/{s}", .{ default_choice.ref.provider, default_choice.ref.id });
            break :blk try self.buildConfigOptions(a, cur_model, "default", null);
        };
        const resp: protocol.SessionOptionsResponse = .{ .config_options = options };
        return self.sendResponse(a, id, try resp.toJson(a));
    }

    fn handleSetConfigOption(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.SetSessionConfigOptionRequest.fromJson(p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/set_config_option params" });
        };
        const session = self.findSession(req.session_id) orelse {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        };
        if (req.value != .id) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Expected select option id" });
        }
        const value = req.value.id;

        const cur_model, const cur_reasoning = blk: {
            session.mailbox_lock.lockUncancelable(self.opts.io);
            defer session.mailbox_lock.unlock(self.opts.io);
            break :blk .{ try a.dupe(u8, session.current_model), try a.dupe(u8, session.current_reasoning) };
        };

        var patch: core.ConfigPatch = .{ .timestamp = nowMs(self.opts.io) };
        var new_model: ?[]u8 = null;
        errdefer if (new_model) |m| self.opts.gpa.free(m);
        var new_reasoning: ?[]u8 = null;
        errdefer if (new_reasoning) |r| self.opts.gpa.free(r);

        if (eql(u8, req.config_id, "model")) {
            const choice = lookupModel(self.opts.config, value) catch {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Unknown model option" });
            };
            if (choice.def.tools != session.tools_enabled) {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Model tool capabilities mismatch" });
            }
            const inherited_r = if (choice.supportsReasoning()) self.opts.config.reasoning else null;
            patch.binding = try makeModelBinding(a, self.opts.http_client, choice, inherited_r);
            new_model = try std.fmt.allocPrint(self.opts.gpa, "{s}/{s}", .{ choice.ref.provider, choice.ref.id });
            // Atomically clear an active thought_level override when switching to a non-reasoning model
            // so the session never enters an unexecutable (plain, high) configuration.
            if (!choice.supportsReasoning()) {
                patch.reasoning = null;
                patch.clear = &.{.reasoning};
                if (!eql(u8, cur_reasoning, "default")) {
                    new_reasoning = try self.opts.gpa.dupe(u8, "default");
                }
            }
        } else if (eql(u8, req.config_id, "thought_level")) {
            if (eql(u8, value, "default")) {
                patch.reasoning = null;
                patch.clear = &.{.reasoning};
            } else {
                const level = std.meta.stringToEnum(core.Reasoning, value) orelse {
                    return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid thought_level value" });
                };
                const current_choice = lookupModel(self.opts.config, cur_model) catch {
                    return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Current model unavailable" });
                };
                if (!current_choice.supportsReasoning()) {
                    return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Selected model does not support reasoning selection" });
                }
                patch.reasoning = level;
            }
            new_reasoning = try self.opts.gpa.dupe(u8, value);
        } else {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Unknown configId" });
        }

        var done: Io.Event = .unset;
        var ctrl: host.driver.ConfigureControl = .{ .patch = patch, .done = &done };
        try session.pushCommand(.{ .configure = &ctrl });
        done.waitUncancelable(self.opts.io);
        if (ctrl.err) |err| {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = @errorName(err) });
        }

        session.mailbox_lock.lockUncancelable(self.opts.io);
        if (new_model) |m| {
            self.opts.gpa.free(session.current_model);
            session.current_model = m;
            new_model = null;
        }
        if (new_reasoning) |r| {
            self.opts.gpa.free(session.current_reasoning);
            session.current_reasoning = r;
            new_reasoning = null;
        }
        session.mailbox_lock.unlock(self.opts.io);

        const options = try session.buildConfigOptions(a);
        session.emitUpdate(a, .{ .config_option_update = options });
        const resp: protocol.SetSessionConfigOptionResponse = .{ .config_options = options };
        return self.sendResponse(a, id, try resp.toJson(a));
    }

    fn handleSetTitle(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.SetSessionTitleRequest.fromJson(p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/set_title params" });
        };
        const title = std.mem.trim(u8, req.title, " \t");
        if (title.len == 0 or title.len > 256 or !std.unicode.utf8ValidateSlice(title)) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Title must be non-empty plain UTF-8 text (<= 256 bytes)" });
        }
        for (title) |b| if (b < 32 or b == 127) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Title must not contain control characters" });
        };

        if (self.findSession(req.session_id)) |session| {
            // Never write into an unpublished `.pending-<id>` creation directory;
            // store in memory and flush atomically once the session directory is published.
            const owned = try self.opts.gpa.dupe(u8, title);
            const already_published = session.published.load(.acquire);
            const updated_now = nowMs(self.opts.io);
            session.mailbox_lock.lockUncancelable(self.opts.io);
            if (session.title) |old| self.opts.gpa.free(old);
            session.title = owned;
            session.title_dirty = !already_published;
            session.updated_at_ms.store(updated_now, .release);
            session.mailbox_lock.unlock(self.opts.io);

            if (already_published) {
                try persistTitleFile(self.opts.io, session.disk.dir, title);
            }

            var ts_buf: [32]u8 = undefined;
            session.emitUpdate(a, .{ .session_info_update = .{
                .title = .{ .set = title },
                .updated_at = .{ .set = protocol.formatRfc3339(&ts_buf, updated_now) },
            } });
            return self.sendResponse(a, id, try (protocol.SetSessionTitleResponse{ .title = title }).toJson(a));
        }

        // Closed persisted session: verify state.json and acquire writer.lock before updating title.
        const tid = core.ThreadId.parse(req.session_id) catch {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        };
        switch (self.hasPersistedState(tid)) {
            .missing => return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id)),
            .busy => return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Session is currently active in another process" }),
            .ready => {},
        }
        const hex = tid.hex();
        const dir = self.opts.threads_dir.openDir(self.opts.io, &hex, .{ .follow_symlinks = false }) catch {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        };
        defer dir.close(self.opts.io);
        const lock = dir.createFile(self.opts.io, "writer.lock", .{
            .read = true,
            .truncate = false,
            .lock = .exclusive,
            .lock_nonblocking = true,
        }) catch |err| switch (err) {
            error.WouldBlock => return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Session is currently active in another process" }),
            else => return err,
        };
        defer lock.close(self.opts.io);
        const held = try lock.stat(self.opts.io);
        const named = try dir.statFile(self.opts.io, "writer.lock", .{ .follow_symlinks = false });
        if (held.kind != .file or held.nlink != 1 or named.kind != .file or named.inode != held.inode) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Unsafe session lock state" });
        }
        try persistTitleFile(self.opts.io, dir, title);
        return self.sendResponse(a, id, try (protocol.SetSessionTitleResponse{ .title = title }).toJson(a));
    }

    fn handlePrompt(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.PromptRequest.fromJson(a, p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid session/prompt params" });
        };
        const session = self.findSession(req.session_id) orelse {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        };

        const converted = convertPromptBlocks(a, req.prompt) catch |err| {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = @errorName(err) });
        };
        if (converted.blocks.len == 0) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Prompt contains no supported content" });
        }

        var done: Io.Event = .unset;
        var ctrl: host.driver.PromptControl = .{
            .prompt = .{
                .timestamp = nowMs(self.opts.io),
                .request_id = req.idempotency_key,
                .content = converted.blocks,
            },
            .done = &done,
        };
        try session.pushCommand(.{ .prompt = .{ .ctrl = &ctrl, .images = converted.images } });
        done.waitUncancelable(self.opts.io);

        if (ctrl.err) |err| {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = @errorName(err) });
        }
        if (ctrl.rejected) |failure| {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = failure.message });
        }
        const receipt = ctrl.receipt orelse {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Prompt did not produce a receipt" });
        };
        const mid = try std.fmt.allocPrint(a, "{d}", .{@backingInt(receipt.entry)});
        return self.sendResponse(a, id, try (protocol.PromptResponse{ .message_id = mid }).toJson(a));
    }

    fn handleToolCallCancel(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing params" });
        const req = protocol.CancelToolCallRequest.fromJson(p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid tool_call/cancel params" });
        };
        if (self.findSession(req.session_id) == null) {
            return self.sendError(a, id, try protocol.RpcError.sessionNotFound(a, req.session_id));
        }
        // Individual tool call cancellation is not advertised or supported; never cancel the enclosing turn.
        return self.sendError(a, id, .{
            .code = protocol.ErrorCode.invalid_params,
            .message = "Tool call cannot be cancelled individually",
        });
    }

    fn collectAuthMethods(self: *Agent, a: Allocator) ![]const protocol.AuthMethod {
        // Per ACP v2, only advertise `authMethods` when a live `auth/login` & `auth/logout`
        // handler is actually configured on this Agent.
        if (self.opts.auth_handler) |h| {
            return h.methods(h.context, a);
        }
        return &.{};
    }

    fn computeAuthStatus(self: *Agent, a: Allocator) !protocol.AuthStatusResponse {
        if (self.opts.auth_handler) |h| {
            if (h.status) |status_fn| return status_fn(h.context, a);
        }
        const active_choice: ?host.config.Choice = lookupModel(self.opts.config, self.opts.model_override) catch null;
        const store: host.auth.Store = .{ .io = self.opts.io, .dir = self.opts.user_dir };

        var accounts: std.ArrayList(protocol.AuthAccount) = .empty;
        var seen_providers: std.ArrayList(Text) = .empty;
        var active_state: ?protocol.AuthState = null;
        var any_auth = false;
        var any_unauth = false;
        var any_anon = false;

        for (self.opts.config.choices) |choice| {
            var dup = false;
            for (seen_providers.items) |pid| if (eql(u8, pid, choice.provider.id)) {
                dup = true;
                break;
            };
            if (dup) continue;
            try seen_providers.append(a, choice.provider.id);

            const is_active = if (active_choice) |ac| eql(u8, ac.provider.id, choice.provider.id) else false;
            var state: protocol.AuthState = .unauthenticated;
            var desc: Text = "Credentials missing";

            if (choice.anonymous) {
                state = .not_required;
                desc = "No authentication required";
                any_anon = true;
            } else if (choice.oauth != null) {
                if (store.hasValidOAuth(a, choice.target())) {
                    state = .authenticated;
                    desc = "OAuth session";
                    any_auth = true;
                } else {
                    state = .unauthenticated;
                    desc = "OAuth login required";
                    any_unauth = true;
                }
            } else {
                const stored_key = store.apiKey(a, choice.provider.id, choice.provider.base_url) catch null;
                if (stored_key != null and stored_key.?.len != 0) {
                    state = .authenticated;
                    desc = "Stored API key";
                    any_auth = true;
                } else if (choice.environmentKey()) |env_name| {
                    if (self.opts.environ_map.get(env_name)) |val| {
                        if (val.len != 0) {
                            state = .authenticated;
                            desc = "Environment API key";
                            any_auth = true;
                        } else {
                            any_unauth = true;
                        }
                    } else {
                        any_unauth = true;
                    }
                } else {
                    any_unauth = true;
                }
            }

            if (is_active) active_state = state;
            try accounts.append(a, .{
                .label = choice.provider.id,
                .description = desc,
                .active = is_active,
            });
        }

        const overall: protocol.AuthState = if (active_state) |st|
            st
        else if (seen_providers.items.len == 0)
            .unknown
        else if (any_auth)
            .authenticated
        else if (any_anon and !any_unauth)
            .not_required
        else
            .unauthenticated;

        return .{
            .state = overall,
            .accounts = accounts.items,
        };
    }

    fn emitAuthStatusUpdate(self: *Agent, a: Allocator) void {
        const status = self.computeAuthStatus(a) catch return;
        const params = status.toJson(a) catch return;
        const wire = protocol.encodeNotification(a, protocol.methods.auth_status_update, params) catch return;
        self.opts.transport.writeFrame(wire) catch {};
    }

    fn handleAuthStatus(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        if (params) |p| if (p != .object) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid auth/status params" });
        };
        const status = try self.computeAuthStatus(a);
        return self.sendResponse(a, id, try status.toJson(a));
    }

    fn handleAuthLogin(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const methods = try self.collectAuthMethods(a);
        if (methods.len == 0) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.method_not_found, .message = "Authentication login is not available" });
        }
        const p = params orelse return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Missing auth/login params" });
        const req = protocol.LoginAuthRequest.fromJson(p) catch {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid auth/login params" });
        };
        var found = false;
        for (methods) |m| {
            if (m.kind == .agent and eql(u8, m.method_id, req.method_id)) {
                found = true;
                break;
            }
        }
        if (!found) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Unknown auth methodId" });
        }
        if (self.opts.auth_handler) |h| {
            h.login(h.context, a, req.method_id) catch |err| {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = @errorName(err) });
            };
            self.emitAuthStatusUpdate(a);
            return self.sendResponse(a, id, .{ .object = .empty });
        }
        return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = "Interactive OAuth login requires terminal CLI; run `octoii login`" });
    }

    fn handleAuthLogout(self: *Agent, a: Allocator, id: protocol.RequestId, params: ?V) !void {
        const methods = try self.collectAuthMethods(a);
        if (methods.len == 0) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.method_not_found, .message = "Authentication logout is not available" });
        }
        if (params) |p| if (p != .object) {
            return self.sendError(a, id, .{ .code = protocol.ErrorCode.invalid_params, .message = "Invalid auth/logout params" });
        };
        if (self.opts.auth_handler) |h| {
            h.logout(h.context, a) catch |err| {
                return self.sendError(a, id, .{ .code = protocol.ErrorCode.internal_error, .message = @errorName(err) });
            };
        } else {
            const store: host.auth.Store = .{ .io = self.opts.io, .dir = self.opts.user_dir };
            for (methods) |m| if (m.kind == .agent) {
                store.logout(a, m.method_id, false) catch {};
            };
        }
        self.emitAuthStatusUpdate(a);
        return self.sendResponse(a, id, .{ .object = .empty });
    }

    fn buildConfigOptions(self: *Agent, a: Allocator, current_model: Text, current_reasoning: Text, required_tools: ?bool) ![]const protocol.SessionConfigOption {
        var model_opts: std.ArrayList(protocol.SessionConfigSelectOption) = .empty;
        for (self.opts.config.choices) |choice| {
            if (required_tools) |rt| if (choice.def.tools != rt) continue;
            const val = try std.fmt.allocPrint(a, "{s}/{s}", .{ choice.ref.provider, choice.ref.id });
            const display = choice.def.name orelse val;
            try model_opts.append(a, .{ .value = val, .name = display });
        }
        const supports_reasoning = if (lookupModel(self.opts.config, current_model)) |c| c.supportsReasoning() else |_| true;
        const reasoning_opts_all = [_]protocol.SessionConfigSelectOption{
            .{ .value = "default", .name = "Model Default" },
            .{ .value = "off", .name = "Off" },
            .{ .value = "minimal", .name = "Minimal" },
            .{ .value = "low", .name = "Low" },
            .{ .value = "medium", .name = "Medium" },
            .{ .value = "high", .name = "High" },
            .{ .value = "xhigh", .name = "Extra High" },
            .{ .value = "max", .name = "Max" },
        };
        const reasoning_opts_plain = [_]protocol.SessionConfigSelectOption{
            .{ .value = "default", .name = "Model Default" },
        };
        const effective_reasoning_val = if (supports_reasoning) current_reasoning else "default";
        var out: std.ArrayList(protocol.SessionConfigOption) = .empty;
        try out.append(a, .{
            .config_id = "model",
            .name = "Model",
            .category = "model",
            .current_value = current_model,
            .options = model_opts.items,
        });
        try out.append(a, .{
            .config_id = "thought_level",
            .name = "Reasoning",
            .category = "thought_level",
            .current_value = effective_reasoning_val,
            .options = try a.dupe(protocol.SessionConfigSelectOption, if (supports_reasoning) &reasoning_opts_all else &reasoning_opts_plain),
        });
        return out.items;
    }

    fn findSession(self: *Agent, id_str: Text) ?*ManagedSession {
        for (self.sessions.items) |s| if (eql(u8, &s.id_hex, id_str)) return s;
        return null;
    }

    fn detachSession(self: *Agent, id_str: Text) ?*ManagedSession {
        for (self.sessions.items, 0..) |s, i| {
            if (eql(u8, &s.id_hex, id_str)) return self.sessions.swapRemove(i);
        }
        return null;
    }

    fn sendResponse(self: *Agent, a: Allocator, id: protocol.RequestId, result: V) !void {
        const wire = try protocol.encodeResponse(a, id, result);
        try self.opts.transport.writeFrame(wire);
    }

    fn sendError(self: *Agent, a: Allocator, id: ?protocol.RequestId, err: protocol.RpcError) !void {
        const wire = try protocol.encodeError(a, id, err);
        try self.opts.transport.writeFrame(wire);
    }
};

const ConvertedPrompt = struct {
    blocks: []const core.Content,
    images: []const []const u8,
};

fn convertPromptBlocks(a: Allocator, blocks: []const protocol.ContentBlock) !ConvertedPrompt {
    var out: std.ArrayList(core.Content) = .empty;
    var images: std.ArrayList([]const u8) = .empty;
    for (blocks) |blk| switch (blk) {
        .text => |t| {
            if (!std.unicode.utf8ValidateSlice(t)) return error.InvalidInput;
            try out.append(a, .{ .text = .{ .text = try a.dupe(u8, t) } });
        },
        .resource_link => |rl| {
            const rendered = if (rl.description) |d|
                try std.fmt.allocPrint(a, "[Resource: {s} ({s}) — {s}]", .{ rl.name, rl.uri, d })
            else
                try std.fmt.allocPrint(a, "[Resource: {s} ({s})]", .{ rl.name, rl.uri });
            try out.append(a, .{ .text = .{ .text = rendered } });
        },
        .image => |img| {
            const decoded_len = std.base64.standard.Decoder.calcSizeForSlice(img.data) catch return error.InvalidImage;
            if (decoded_len == 0 or decoded_len > core.env_image.Image.max_source_bytes) return error.ImageTooLarge;
            const raw = try a.alloc(u8, decoded_len);
            std.base64.standard.Decoder.decode(raw, img.data) catch return error.InvalidImage;
            const inspected = (try core.env_image.Image.inspectSource(raw)) orelse return error.InvalidImage;
            var fit_buf: []const u8 = "";
            const prepared = try inspected.fit(a, &fit_buf);
            var digest: [32]u8 = undefined;
            std.crypto.hash.Blake3.hash(prepared.data, &digest, .{});
            const hex = try a.dupe(u8, &std.fmt.bytesToHex(digest, .lower));

            try images.append(a, prepared.data);
            try out.append(a, .{ .image = .{
                .blob = hex,
                .mime_type = prepared.format.mimeType(),
                .width = prepared.width,
                .height = prepared.height,
            } });
        },
        .unknown => return error.UnsupportedContentBlock,
    };
    return .{ .blocks = out.items, .images = images.items };
}

fn makeModelBinding(
    a: Allocator,
    http_client: *std.http.Client,
    choice: host.config.Choice,
    reasoning: ?core.Reasoning,
) !core.ModelBinding {
    const protocol_kind = choice.def.protocol orelse choice.provider.protocol;
    const probe_http: host.HttpProvider = .{ .client = http_client, .definition = choice.provider, .streaming = choice.streaming };
    const source_url = try probe_http.source(a, choice.ref);
    return .{
        .ref = choice.ref,
        .source = source_url,
        .context_window = choice.def.context_window,
        .max_output_tokens = choice.def.max_output_tokens,
        .options = .{ .reasoning = reasoning },
        .images = if (!choice.def.image_input) .none else if (protocol_kind == .completions) .user else .all,
    };
}

fn persistTitleFile(io: Io, dir: Dir, title: Text) !void {
    var tmp = try dir.createFileAtomic(io, "title", .{ .permissions = .fromMode(0o600), .replace = true });
    defer tmp.deinit(io);
    try tmp.file.writePositionalAll(io, title, 0);
    try tmp.file.sync(io);
    try tmp.replace(io);
}

fn pendingDirName(id: core.ThreadId) [".pending-".len + 32]u8 {
    return ".pending-".* ++ id.hex();
}

fn savedInstructions(a: Allocator, gpa: Allocator, disk: *host.DiskStore, id: core.ThreadId) !?Text {
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const s = scratch.allocator();
    const loaded = disk.load(s, .{ .id = id, .ticket = .{ .id = @fromBackingInt(1) } }) catch return null;
    if (loaded.result != .snapshot) return null;
    for (loaded.result.snapshot.segments) |segment| {
        var lines = std.mem.splitScalar(u8, segment, '\n');
        while (lines.next()) |line| {
            if (line.len == 0) continue;
            const entry = std.json.parseFromSliceLeaky(V, s, line, .{}) catch continue;
            if (entry != .object) continue;
            const kind = entry.object.get("type") orelse continue;
            if (kind != .string or !eql(u8, kind.string, "message")) continue;
            const m = entry.object.get("message") orelse continue;
            if (m != .object) continue;
            const role = m.object.get("role") orelse continue;
            if (role != .string or !eql(u8, role.string, "system")) continue;
            const content = m.object.get("content") orelse continue;
            if (content == .string) return try a.dupe(u8, content.string);
        }
    }
    return null;
}

fn userContentToAcp(a: Allocator, content: []const core.Content) ![]const protocol.ContentBlock {
    var out: std.ArrayList(protocol.ContentBlock) = .empty;
    for (content) |part| switch (part) {
        .text => |t| try out.append(a, .{ .text = t.text }),
        .image => |img| try out.append(a, .{ .text = try std.fmt.allocPrint(a, "[image {s} {d}x{d}]", .{ img.mime_type, img.width, img.height }) }),
    };
    return out.items;
}

fn classifyToolKind(name: Text) protocol.ToolKind {
    if (eql(u8, name, "read")) return .read;
    if (eql(u8, name, "write") or eql(u8, name, "edit")) return .edit;
    if (eql(u8, name, "grep") or eql(u8, name, "glob")) return .search;
    if (eql(u8, name, "shell") or eql(u8, name, "execute")) return .execute;
    return .other;
}

fn newThreadId(io: Io) core.ThreadId {
    var bytes: [10]u8 = undefined;
    io.random(&bytes);
    return core.ThreadId.init(@intCast(nowMs(io)), @truncate(std.mem.readInt(u80, &bytes, .little)));
}

fn nowMs(io: Io) u64 {
    return host.driver.now(io);
}

fn cloneMcpServers(a: Allocator, servers: []const protocol.McpServer) ![]const protocol.McpServer {
    if (servers.len == 0) return &.{};
    const out = try a.alloc(protocol.McpServer, servers.len);
    for (servers, 0..) |srv, i| {
        out[i] = switch (srv) {
            .stdio => |s| blk: {
                const args = try a.alloc(Text, s.args.len);
                for (s.args, 0..) |arg, j| args[j] = try a.dupe(u8, arg);
                const env = try a.alloc(protocol.EnvVariable, s.env.len);
                for (s.env, 0..) |ev, j| env[j] = .{
                    .name = try a.dupe(u8, ev.name),
                    .value = try a.dupe(u8, ev.value),
                };
                break :blk .{ .stdio = .{
                    .name = try a.dupe(u8, s.name),
                    .command = try a.dupe(u8, s.command),
                    .args = args,
                    .env = env,
                } };
            },
            .http => |h| blk: {
                const headers = try a.alloc(protocol.HttpHeader, h.headers.len);
                for (h.headers, 0..) |hdr, j| headers[j] = .{
                    .name = try a.dupe(u8, hdr.name),
                    .value = try a.dupe(u8, hdr.value),
                };
                break :blk .{ .http = .{
                    .name = try a.dupe(u8, h.name),
                    .url = try a.dupe(u8, h.url),
                    .headers = headers,
                } };
            },
        };
    }
    return out;
}

fn effectiveEnvValue(env: []const protocol.EnvVariable, name: Text) ?Text {
    var i = env.len;
    while (i > 0) {
        i -= 1;
        if (eql(u8, env[i].name, name)) return env[i].value;
    }
    return null;
}

fn envMapsEqual(left: []const protocol.EnvVariable, right: []const protocol.EnvVariable) bool {
    for (left) |e| {
        const rv = effectiveEnvValue(right, e.name) orelse return false;
        const lv = effectiveEnvValue(left, e.name).?;
        if (!eql(u8, lv, rv)) return false;
    }
    for (right) |e| {
        if (effectiveEnvValue(left, e.name) == null) return false;
    }
    return true;
}

fn effectiveHeaderValue(headers: []const protocol.HttpHeader, name: Text) ?Text {
    var i = headers.len;
    while (i > 0) {
        i -= 1;
        if (eql(u8, headers[i].name, name)) return headers[i].value;
    }
    return null;
}

fn headerMapsEqual(left: []const protocol.HttpHeader, right: []const protocol.HttpHeader) bool {
    for (left) |h| {
        const rv = effectiveHeaderValue(right, h.name) orelse return false;
        const lv = effectiveHeaderValue(left, h.name).?;
        if (!eql(u8, lv, rv)) return false;
    }
    for (right) |h| {
        if (effectiveHeaderValue(left, h.name) == null) return false;
    }
    return true;
}

fn mcpServerName(srv: protocol.McpServer) Text {
    return switch (srv) {
        .stdio => |s| s.name,
        .http => |h| h.name,
    };
}

fn mcpServerEqual(l: protocol.McpServer, r: protocol.McpServer) bool {
    if (std.meta.activeTag(l) != std.meta.activeTag(r)) return false;
    return switch (l) {
        .stdio => |ls| blk: {
            const rs = r.stdio;
            if (!eql(u8, ls.name, rs.name) or !eql(u8, ls.command, rs.command)) break :blk false;
            if (ls.args.len != rs.args.len) break :blk false;
            for (ls.args, rs.args) |la, ra| if (!eql(u8, la, ra)) break :blk false;
            break :blk envMapsEqual(ls.env, rs.env);
        },
        .http => |lh| blk: {
            const rh = r.http;
            if (!eql(u8, lh.name, rh.name) or !eql(u8, lh.url, rh.url)) break :blk false;
            break :blk headerMapsEqual(lh.headers, rh.headers);
        },
    };
}

fn mcpServersEqual(left: []const protocol.McpServer, right: []const protocol.McpServer) bool {
    if (left.len != right.len) return false;
    for (left) |l| {
        const name = mcpServerName(l);
        var matched = false;
        for (right) |r| {
            if (eql(u8, mcpServerName(r), name)) {
                if (!mcpServerEqual(l, r)) return false;
                matched = true;
                break;
            }
        }
        if (!matched) return false;
    }
    return true;
}

fn truncateUtf8(a: Allocator, s: Text, limit: usize) !Text {
    if (s.len <= limit) return s;
    var end = limit;
    while (end > 0 and (s[end] & 0xC0) == 0x80) end -= 1;
    return std.fmt.allocPrint(a, "{s}...", .{s[0..end]});
}

fn findRoot(io: Io, cwd: Text, home: Text, gpa: Allocator) ![]u8 {
    var dir = cwd;
    while (!eql(u8, dir, home)) {
        const git = try std.fs.path.join(gpa, &.{ dir, ".git" });
        defer gpa.free(git);
        if (Dir.accessAbsolute(io, git, .{})) |_| return gpa.dupe(u8, dir) else |err| if (err != error.FileNotFound) return err;
        dir = std.fs.path.dirname(dir) orelse break;
    }
    return gpa.dupe(u8, cwd);
}
