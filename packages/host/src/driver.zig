//! Only the foreground driver steps the Thread. Workers own their inputs.
//! Child invocations are copied and queued so revocation can stop unstarted work.
const std = @import("std");
const core = @import("octoii_core");
const kernel = core.thread;
const storage = core.storage;
const tools = core.tools;
const discovery = core.env_discovery;
const skills_ext = @import("octoii_extensions").skills;
const ids = core.ids;
const provider = core.model_provider;
const Event = core.Event;
const A = std.mem.Allocator;
const Text = []const u8;
const Io = std.Io;
const Arena = std.heap.ArenaAllocator;
const Input = kernel.Input;
const Output = kernel.Output;

pub fn now(io: Io) u64 {
    return @intCast(@max(0, Io.Clock.real.now(io).toMilliseconds()));
}

const Job = struct {
    arena: Arena,
    action: union(enum) { tool: tools.Invocation, discover: discovery.Request, hook: tools.Hook },
    cancelled: bool = false,

    fn init(gpa: A, effect: core.Effect) !Job {
        var arena = Arena.init(gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        switch (effect) {
            .hook => |hook| {
                const owned = try snapshot(a, hook);
                return .{ .arena = arena, .action = .{ .hook = owned } };
            },
            .tool => |call| {
                const owned = tools.Invocation{ .name = try a.dupe(u8, call.name), .ticket = call.ticket, .arguments = try tools.cloneJson(a, call.arguments) };
                return .{ .arena = arena, .action = .{ .tool = owned } };
            },
            .discover => |q| {
                var owned = q;
                owned.binding = try a.dupe(u8, q.binding);
                if (q.query == .paths) owned.query = .{ .paths = try copyPaths(a, q.query.paths) };
                owned.retained_paths = try copyPaths(a, q.retained_paths);
                return .{ .arena = arena, .action = .{ .discover = owned } };
            },
            else => unreachable,
        }
    }
    fn copyPaths(a: A, items: []const Text) ![]const Text {
        const paths = try a.alloc(Text, items.len);
        for (paths, items) |*dest, item| dest.* = try a.dupe(u8, item);
        return paths;
    }
};

pub const Observer = struct {
    context: *anyopaque,
    event: *const fn (*anyopaque, Event) anyerror!void,
};

/// Handlers run outside Thread.step. Borrow arguments only during the call.
/// Use the supplied arena for any replacement fields.
pub const HookHandlers = struct {
    context: *anyopaque,
    before: ?*const fn (*anyopaque, Io, A, tools.Hook) anyerror!tools.HookAction = null,
    after: ?*const fn (*anyopaque, Io, A, tools.Hook) anyerror!tools.ToolResultPatch = null,

    fn resolve(self: HookHandlers, io: Io, a: A, hook: tools.Hook) !Input {
        const ticket = hook.call.ticket;
        switch (hook.phase) {
            .before => {
                const handler = self.before orelse return error.MissingHookHandler;
                const action = handler(self.context, io, a, hook) catch |err| switch (err) {
                    error.Canceled, error.OutOfMemory => return err,
                    else => tools.HookAction{ .failed = "Before-tool handler failed." },
                };
                return .{ .hook_resolved = .{ .ticket = ticket, .timestamp = now(io), .action = action } };
            },
            .after => {
                const handler = self.after orelse return error.MissingHookHandler;
                const patch = handler(self.context, io, a, hook) catch |err| switch (err) {
                    error.Canceled, error.OutOfMemory => return err,
                    else => null,
                };
                return .{ .transformed = .{ .ticket = ticket, .timestamp = now(io), .patch = patch } };
            },
        }
    }
};

pub const External = struct {
    reconnect: ?*const fn (*anyopaque) anyerror!void = null,
    refresh: ?*const fn (*anyopaque) anyerror!void = null,
    context: *anyopaque,
    call: *const fn (*anyopaque, Io, A, tools.Invocation, u64) anyerror!tools.ToolResult,
};

pub const PromptControl = struct {
    prompt: kernel.Prompt,
    done: *Io.Event,
    receipt: ?core.Receipt = null,
    rejected: ?core.InputError = null,
    err: ?anyerror = null,
};

pub const ConfigureControl = struct {
    patch: kernel.ConfigPatch,
    done: *Io.Event,
    err: ?anyerror = null,
};

pub const Control = union(enum) {
    configure: kernel.ConfigPatch,
    configure_request: *ConfigureControl,
    prompt: Text,
    prompt_request: *PromptControl,
    cancel,
    compact,
    model: Text,
    progress: tools.Progress,
};

pub const Models = struct {
    context: *anyopaque,
    resolve: *const fn (*anyopaque, A, core.ModelRef) anyerror!provider.Provider,
    select: *const fn (*anyopaque, Text) anyerror!void,
};

/// Submitted text is borrowed until the next wait or poll. A host with
/// buffered controls can also return one ready command without blocking.
pub const Controls = struct {
    context: *anyopaque,
    wait: *const fn (*anyopaque, *const Io.Event) anyerror!?Control,
    poll: ?*const fn (*anyopaque) anyerror!?Control = null,
    notice: *const fn (*anyopaque, Text) anyerror!void,
    progress: ?*const fn (*anyopaque, Io, tools.Progress) void = null,
    /// When true, the attached observer already renders steering acceptance
    /// from input_accepted, so the driver suppresses its fallback notice.
    guidance_displayed: bool = false,
};

const Request = core.ModelRequest;
const Env = core.ExecutionEnv;

// A steering commit may invalidate any slice in the outstanding request.
// Copy the typed request directly, including opaque provider JSON.
pub fn cloneOutputs(a: A, out: []const Output) ![]const Output {
    return snapshot(a, out);
}

fn snapshot(a: A, value: anytype) !@TypeOf(value) {
    const T = @TypeOf(value);
    if (T == Text) return a.dupe(u8, value);
    if (T == std.json.Value) return tools.cloneJson(a, value);
    switch (@typeInfo(T)) {
        .pointer => |ptr| {
            const items = try a.alloc(ptr.child, value.len);
            for (items, value) |*dest, item| dest.* = try snapshot(a, item);
            return items;
        },
        .@"struct" => |info| {
            var copy: T = undefined;
            inline for (info.field_names) |name| @field(copy, name) = try snapshot(a, @field(value, name));
            return copy;
        },
        .@"union" => switch (value) {
            inline else => |v, tag| return @unionInit(T, @tagName(tag), try snapshot(a, v)),
        },
        .optional => return if (value) |v| try snapshot(a, v) else null,
        .array => |arr| {
            var copy: T = undefined;
            for (0..arr.len) |i| copy[i] = try snapshot(a, value[i]);
            return copy;
        },
        .bool, .int, .float, .@"enum", .void => return value,
        else => @compileError("Unsupported request field: " ++ @typeName(T)),
    }
}

const ShellUpdates = struct {
    ui: Controls,
    io: Io,
    ticket: ids.Ticket,

    fn emit(ctx: *anyopaque, bytes: Text) void {
        const self: *@This() = @ptrCast(@alignCast(ctx));
        // Only display a short printable line. Shell bytes may contain
        // arbitrary control sequences and incomplete UTF-8 at either edge.
        var buf: [128]u8 = undefined;
        var n: usize = 0;
        for (bytes[bytes.len -| buf.len..]) |c| {
            if (c >= 32 and c < 127) {
                buf[n] = c;
                n += 1;
            }
        }
        if (n != 0) self.ui.progress.?(self.ui.context, self.io, .{ .ticket = self.ticket, .output = buf[0..n] });
    }
};

// The transport owns its arena until joined. A bounded, cancellable queue
// transfers copied fragments to the only caller allowed to step the Thread.
const ModelFeed = struct {
    io: Io,
    arena: A,
    queue: Io.Queue(provider.Fragment),
    ready: Io.Event = .unset,
    bytes: usize = 0,
    count: usize = 0,
    plain: bool = false,

    fn push(self: *ModelFeed, fragment: provider.Fragment) !void {
        const bytes = switch (fragment) {
            .began => |v| v.name orelse "",
            .delta => |v| v.text,
            .ended => |v| v.snapshot orelse "",
        };
        if (self.count == 65536 or bytes.len > provider.max_response - self.bytes) return error.ResponseTooLarge;
        self.count += 1;
        self.bytes += bytes.len;
        try self.queue.putOne(self.io, try snapshot(self.arena, fragment));
        self.ready.set(self.io);
    }

    fn send(ptr: *anyopaque, value: provider.Fragment) !void {
        const self: *ModelFeed = @ptrCast(@alignCast(ptr));
        if (self.plain) return error.InvalidStream;
        try self.push(value);
    }

    fn text(ptr: *anyopaque, bytes: Text) !void {
        const self: *ModelFeed = @ptrCast(@alignCast(ptr));
        if (bytes.len == 0) return;
        if (!self.plain) {
            if (self.count != 0) return error.InvalidStream;
            self.plain = true;
            try self.push(.{ .began = .{ .index = 0, .part = .text } });
        }
        try self.push(.{ .delta = .{ .index = 0, .part = .text, .text = bytes } });
    }

    fn run(self: *ModelFeed, driver: *Driver, request: Request) anyerror!Input {
        defer {
            self.queue.close(self.io);
            self.ready.set(self.io);
        }
        const result = driver.generate(self.arena, request, .{ .context = self, .text = text, .fragment = send }) catch |err| switch (err) {
            error.Canceled, error.OutOfMemory => return err,
            else => if (self.count == 0) return err else core.ModelResponse{ .status = .incomplete },
        };
        if (self.plain and result.status == .completed and result.failure == null) {
            const blocks = result.content orelse &.{};
            const suffix = if (blocks.len == 1 and blocks[0] == .text) blocks[0].text.text else null;
            try self.push(.{ .ended = .{ .index = 0, .part = .text, .snapshot = suffix } });
        }
        return .{ .model_event = .{ .timestamp = now(self.io), .ticket = request.ticket, .data = .{ .finished = result } } };
    }
};

const Task = union(enum) {
    model: Request,
    hook: tools.Hook,
    timer: @FieldType(core.Effect, "timer"),
    tool: struct { call: tools.Invocation, env: ?Env, builtin: bool },

    fn run(task: Task, driver: *Driver, a: A, done: ?*Io.Event) anyerror!Input {
        const io = driver.io;
        defer if (done) |signal| signal.set(io);
        switch (task) {
            .hook => |hook| return (driver.hooks orelse return error.MissingHookHandler).resolve(io, a, hook),
            .model => |req| {
                const reply = try driver.generate(a, req, null);
                return .{ .model_event = .{ .timestamp = now(io), .ticket = req.ticket, .data = .{ .finished = reply } } };
            },
            .timer => |timer| {
                const remaining = timer.due_ms -| now(io);
                if (remaining > 0) try io.sleep(.fromMilliseconds(@intCast(remaining)), .awake);
                return .{ .wake = .{ .timestamp = @max(timer.due_ms, now(io)), .ticket = timer.ticket } };
            },
            .tool => |t| {
                var updates: ShellUpdates = undefined;
                const sink: ?core.ShellProgress = if (driver.controls != null and driver.controls.?.progress != null and std.mem.eql(u8, t.call.name, "shell")) blk: {
                    updates = .{ .ui = driver.controls.?, .io = io, .ticket = t.call.ticket };
                    break :blk .{ .context = &updates, .emit = ShellUpdates.emit };
                } else null;
                var result = if (t.builtin)
                    try tools.executeWithProgress(t.env orelse return error.MissingEnvironment, io, a, t.call, now(io), sink)
                else if (driver.external) |ext|
                    try ext.call(ext.context, io, a, t.call, now(io))
                else
                    return error.Unavailable;
                result.timestamp = now(io);
                return .{ .tool_result = result };
            },
        }
    }
};

fn revoke(jobs: *std.ArrayList(Job), ticket: ids.Ticket) void {
    for (jobs.items, 0..) |*job, i| switch (job.action) {
        .tool => |t| if (std.meta.eql(ticket, t.ticket)) {
            job.cancelled = true;
            return;
        },
        inline .discover, .hook => |q, tag| if (std.meta.eql(ticket, if (tag == .hook) q.call.ticket else q.ticket)) {
            job.arena.deinit();
            _ = jobs.orderedRemove(i);
            return;
        },
    };
}

// Workers never advance the Thread. Job arenas and Future addresses stay
// stable until the foreground has consumed the matching completion.
const Reads = struct {
    const Worker = struct {
        job: Job = undefined,
        future: ?Io.Future(anyerror!Input) = null,

        fn run(w: *Worker, pool: *Reads, driver: *Driver, env: Env) anyerror!Input {
            defer {
                pool.completed.putOneUncancelable(driver.io, w) catch unreachable;
                pool.ready.set(driver.io);
            }
            const task = Task{ .tool = .{ .call = w.job.action.tool, .env = env, .builtin = true } };
            return task.run(driver, w.job.arena.allocator(), null);
        }
    };
    workers: [tools.Reads.limit]Worker = @splat(.{}),
    completed: Io.Queue(*Worker),
    ready: Io.Event = .unset,
    count: usize = 0,

    fn deinit(pool: *Reads, io: Io) void {
        for (&pool.workers) |*w| if (w.future) |*future| {
            _ = future.cancel(io) catch {};
            w.job.arena.deinit();
        };
    }

    fn cancel(pool: *Reads, io: Io, ticket: ids.Ticket) bool {
        for (&pool.workers) |*w| if (w.future) |*future| {
            if (!std.meta.eql(ticket, w.job.action.tool.ticket)) continue;
            _ = future.cancel(io) catch {};
            return true;
        };
        return false;
    }

    fn fill(pool: *Reads, driver: *Driver, th: *kernel.Thread, jobs: *std.ArrayList(Job)) !void {
        if (pool.count == 0 and jobs.items.len < 2) return;
        for (&pool.workers) |*w| {
            if (jobs.items.len == 0) break;
            if (w.future != null) continue;
            const job = jobs.items[0];
            if (job.cancelled or job.action != .tool) break;
            const kind = th.caps.catalog.find(job.action.tool.name) orelse break;
            if (kind.replay() != .safe) break;
            const env = try (th.caps.env orelse return error.MissingEnvironment).clone(jobs.items[0].arena.allocator());
            w.job = jobs.items[0];
            w.future = driver.io.concurrent(Worker.run, .{ w, pool, driver, env }) catch {
                // No worker available. Retain the job and use the serial path
                // after joining any outstanding reads.
                break;
            };
            _ = jobs.orderedRemove(0);
            pool.count += 1;
        }
    }

    fn receive(pool: *Reads, driver: *Driver, th: *kernel.Thread, a: A) ![]const Output {
        const io = driver.io;
        var result: [1]*Worker = undefined;
        while (true) {
            pool.ready.reset();
            if (try pool.completed.get(io, &result, 0) != 0) break;
            if (driver.controls) |ui| {
                if (try driver.wait(th, ui, &pool.ready, null, null)) |out| return out;
            } else try pool.ready.wait(io);
        }
        const w = result[0];
        defer {
            w.future = null;
            w.job.arena.deinit();
            pool.count -= 1;
        }
        const input = w.future.?.await(io) catch |err| switch (err) {
            error.Canceled => Input{ .tool_result = .{ .ticket = w.job.action.tool.ticket, .timestamp = now(io), .status = .cancelled, .output = &.{} } },
            else => return err,
        };
        return driver.deliver(th, a, input);
    }
};

pub const Driver = struct {
    controls: ?Controls = null,
    gpa: A,
    io: Io,
    model: ?provider.Provider = null,
    models: ?Models = null,
    store: storage.Store,
    observer: ?Observer = null,
    hooks: ?HookHandlers = null,
    external: ?External = null,
    disk: ?*@import("store.zig").DiskStore = null,
    last_failure: ?core.ModelError = null,

    request_timeout_ms: u32 = 120000,
    skills: bool = false,
    notifying: bool = false,

    fn runDiscovery(self: *const Driver, env: Env, a: A, q: discovery.Request) !discovery.Discovery {
        return if (self.skills)
            skills_ext.discover(env, self.io, a, q, now(self.io))
        else
            discovery.discover(env, self.io, a, q, now(self.io));
    }

    // Event payloads alias the current output batch. A synchronous observer
    // must enqueue commands for a later control boundary.
    fn notify(self: *Driver, event: Event) !void {
        const observer = self.observer orelse return;
        self.notifying = true;
        defer self.notifying = false;
        try observer.event(observer.context, event);
    }

    fn timeout(io: Io, ms: u32) void {
        io.sleep(.fromMilliseconds(ms), .awake) catch {};
    }
    fn generate(self: *Driver, a: A, request: Request, observer: ?provider.Observer) !core.ModelResponse {
        const Outcome = union(enum) { result: anyerror!core.ModelResponse, deadline: void };
        var buffer: [2]Outcome = undefined;
        var select = Io.Select(Outcome).init(self.io, &buffer);
        defer select.cancelDiscard();
        try select.concurrent(.deadline, timeout, .{ self.io, self.request_timeout_ms });
        const target = if (self.models) |models| models.resolve(models.context, a, request.model) catch |err| switch (err) {
            error.MissingCredentials, error.InvalidCredentials, error.EndpointMismatch, error.InsecureAuthFile, error.OAuthLoginRequired, error.OAuthExchangeFailed, error.OAuthTimeout, error.InvalidOAuthResponse => return .{ .status = .failed, .failure = .{ .kind = .authentication, .message = "Could not resolve model credentials." } },
            else => return err,
        } else self.model orelse return error.MissingProvider;
        try select.concurrent(.result, provider.Provider.generate, .{ target, a, request, observer });
        return switch (try select.await()) {
            .result => |reply| reply,
            .deadline => .{ .status = .failed, .failure = .{ .kind = .timeout, .message = "Model request timed out." } },
        };
    }

    fn storageInput(self: *Driver, a: A, e: core.Effect) !Input {
        if (e == .load) {
            const loaded = self.store.load(a, e.load) catch |err| {
                if (err == error.Canceled or err == error.OutOfMemory) return err;
                if (e.load.verify != null) return error.CommitUnconfirmed;
                if (e.load.lookup != null) return .{ .loaded = .{ .ticket = e.load.ticket, .result = .failed } };
                return err;
            };
            // A synchronous store has no later reply to a failed or mismatched
            // verification. Stop before the driver can consume another job.
            if (e.load.verify) |candidate| {
                if (!std.meta.eql(loaded.ticket, e.load.ticket)) return error.CommitUnconfirmed;
                switch (loaded.result) {
                    .verified => |receipt| if (!std.meta.eql(receipt, candidate.receipt())) return error.CommitUnconfirmed,
                    .unpublished => {},
                    else => return error.CommitUnconfirmed,
                }
            }
            return .{ .loaded = loaded };
        }
        const c = e.commit;
        return .{ .committed = self.store.commit(a, c) catch |err| switch (err) {
            error.OutputUnavailable => return .{ .commit_failed = .{ .ticket = c.ticket, .kind = .output_unavailable } },
            error.OutcomeUnknown => return .{ .commit_failed = .{ .ticket = c.ticket, .kind = .unknown } },
            else => return err,
        } };
    }

    // Resolve only storage effects here. The caller consumes the resulting
    // events and any dependent effects exactly once.
    pub fn control(self: *Driver, th: *kernel.Thread, input: Input) ![]const Output {
        if (self.notifying) return error.Busy;
        var arena = Arena.init(self.gpa);
        defer arena.deinit();
        var out = try th.step(input);
        while (out.len == 1 and out[0] == .effect) {
            const e = out[0].effect;
            if (e != .load and e != .commit) break;
            out = try th.step(try self.storageInput(arena.allocator(), e));
        }
        return out;
    }

    pub const AcceptResult = union(enum) {
        accepted: struct { receipt: core.Receipt, out: []const Output },
        rejected: core.InputError,
    };

    /// Drives ONLY `.load` effects (never `.commit`, `.model`, `.tool`, or
    /// `.discover`) so hosts can load persisted thread state and history to
    /// validate cursors/options before committing any side effects.
    pub fn loadOnly(self: *Driver, th: *kernel.Thread, initial: []const Output) ![]const Output {
        if (self.notifying) return error.Busy;
        var arena = Arena.init(self.gpa);
        defer arena.deinit();
        var out = initial;
        while (out.len == 1 and out[0] == .effect and out[0].effect == .load) {
            out = try th.step(try self.storageInput(arena.allocator(), out[0].effect));
        }
        return out;
    }

    /// Resolves pending `.load` and `.commit` storage barriers (never dispatching
    /// `.model`, `.tool`, `.hook`, `.timer`, or `.discover`) so callers can apply
    /// post-restore `.configure` patches at a clean `exchange == .none` boundary.
    pub fn settleStorage(self: *Driver, th: *kernel.Thread, initial: []const Output) ![]const Output {
        if (self.notifying) return error.Busy;
        var arena = Arena.init(self.gpa);
        defer arena.deinit();
        var out = initial;
        while (true) {
            var storage_eff: ?core.Effect = null;
            for (out) |item| {
                if (item == .effect and (item.effect == .load or item.effect == .commit)) {
                    if (storage_eff != null) return error.UnexpectedEffect;
                    storage_eff = item.effect;
                }
            }
            const eff = storage_eff orelse break;
            out = try th.step(try self.storageInput(arena.allocator(), eff));
        }
        return out;
    }

    /// Drives initial discovery/lookup/commit effects for a prompt until the
    /// kernel emits `input_accepted` or `input_rejected`, without starting
    /// model or tool execution yet.
    pub fn acceptPrompt(self: *Driver, th: *kernel.Thread, p: kernel.Prompt) !AcceptResult {
        if (self.notifying) return error.Busy;
        var arena = Arena.init(self.gpa);
        defer arena.deinit();
        var out = try th.step(.{ .prompt = p });
        while (out.len == 1 and out[0] == .effect) {
            const e = out[0].effect;
            if (e == .load or e == .commit) {
                out = try th.step(try self.storageInput(arena.allocator(), e));
            } else if (e == .discover) {
                const env = th.caps.env orelse return error.MissingEnvironment;
                const found = try self.runDiscovery(env, arena.allocator(), e.discover);
                out = try th.step(.{ .discovered = found });
            } else break;
        }
        for (out) |item| if (item == .event) switch (item.event) {
            .input_accepted => |receipt| return .{ .accepted = .{ .receipt = receipt, .out = out } },
            .input_rejected => |failure| return .{ .rejected = failure },
            else => {},
        };
        return error.InputRejected;
    }

    pub fn configure(self: *Driver, th: *kernel.Thread, selection: @FieldType(Input, "configure")) !void {
        if (self.notifying) return error.Busy;
        const out = try self.control(th, .{ .configure = selection });
        for (out) |item| if (item == .effect) return self.drive(th, out, null);
        for (out) |item| try self.notify(item.event);
    }

    fn submit(self: *Driver, th: *kernel.Thread, input: Input) !void {
        const out = try self.control(th, input);
        var accepted = input == .compact;
        for (out) |item| {
            if (item != .event) return error.UnexpectedEffect;
            try self.notify(item.event);
            if (item.event == .input_accepted) accepted = true;
        }
        if (!accepted) return error.InputRejected;
    }

    // While an unaffected worker is still running, consume only the
    // revocations, storage barriers and newly freed sibling slots.
    fn siblings(self: *Driver, th: *kernel.Thread, jobs: *std.ArrayList(Job), initial: []const Output) !void {
        var scratch = Arena.init(self.gpa);
        defer scratch.deinit();
        var batch = initial;
        while (true) {
            var reply: ?Input = null;
            for (batch) |item| switch (item) {
                .event => |ev| try self.notify(ev),
                .effect => |e| switch (e) {
                    .cancel => |ticket| revoke(jobs, ticket),
                    .commit, .load => reply = try self.storageInput(scratch.allocator(), e),
                    .hook, .tool, .discover => {
                        if (jobs.items.len >= 16) return error.QueueFull;
                        jobs.appendAssumeCapacity(try Job.init(self.gpa, e));
                    },
                    else => return error.UnexpectedEffect,
                },
            };
            batch = try th.step(reply orelse return);
        }
    }

    fn wait(self: *Driver, th: *kernel.Thread, ui: Controls, done: *const Io.Event, task: ?Task, jobs: ?*std.ArrayList(Job)) !?[]const Output {
        while (!done.isSet()) {
            const action = try ui.wait(ui.context, done) orelse break;
            if (try self.handleControl(th, ui, action, task, jobs)) |out| return out;
        }
        return null;
    }

    fn handleControl(self: *Driver, th: *kernel.Thread, ui: Controls, action: Control, task: ?Task, jobs: ?*std.ArrayList(Job)) !?[]const Output {
        const progress = if (task != null and task.? == .tool) task.?.tool.call.ticket else null;
        const ts = now(self.io);
        switch (action) {
            .configure => |patch| {
                const out = try self.control(th, .{ .configure = patch });
                if (jobs) |pending| {
                    if (task.? == .hook) for (out) |item| {
                        if (item == .effect and item.effect == .cancel and
                            std.meta.eql(item.effect.cancel, task.?.hook.call.ticket)) return out;
                    };
                    try self.siblings(th, pending, out);
                } else {
                    for (out) |item| if (item == .effect) return out;
                    for (out) |item| try self.notify(item.event);
                }
            },
            .configure_request => |req| {
                defer req.done.set(self.io);
                const out = self.control(th, .{ .configure = req.patch }) catch |err| {
                    req.err = err;
                    return err;
                };
                if (jobs) |pending| {
                    if (task.? == .hook) for (out) |item| {
                        if (item == .effect and item.effect == .cancel and
                            std.meta.eql(item.effect.cancel, task.?.hook.call.ticket)) return out;
                    };
                    try self.siblings(th, pending, out);
                } else {
                    for (out) |item| if (item == .effect) return out;
                    for (out) |item| try self.notify(item.event);
                }
            },
            .prompt_request => |req| {
                defer req.done.set(self.io);
                const out = self.control(th, .{ .prompt = req.prompt }) catch |err| {
                    req.err = err;
                    return err;
                };
                for (out) |item| {
                    if (item != .event) return error.UnexpectedEffect;
                    try self.notify(item.event);
                    switch (item.event) {
                        .input_accepted => |receipt| req.receipt = receipt,
                        .input_rejected => |failure| req.rejected = failure,
                        else => {},
                    }
                }
            },
            .progress => |update| {
                if (progress == null or !std.meta.eql(progress.?, update.ticket)) return null;
                for (try th.step(.{ .tool_progress = update })) |item| {
                    if (item != .event or item.event != .tool_update) return error.UnexpectedEffect;
                    try self.notify(item.event);
                    try ui.notice(ui.context, item.event.tool_update.output);
                }
            },
            .model => |name| {
                const models = self.models orelse return error.MissingProvider;
                models.select(models.context, name) catch |err| {
                    if (th.hasPendingCommit() or err == error.OutOfMemory) return err;
                    try ui.notice(ui.context, @errorName(err));
                    return null;
                };
                try ui.notice(ui.context, "Model selected for the next request.");
            },
            .prompt => |text| {
                const steering = th.currentTurn() != null;
                self.submit(th, .{ .prompt = .{ .timestamp = ts, .content = &.{.{ .text = .{ .text = text } }} } }) catch |err| switch (err) {
                    error.InputRejected => {
                        try ui.notice(ui.context, "Input rejected.");
                        return null;
                    },
                    else => return err,
                };
                if (!steering) {
                    try ui.notice(ui.context, "Task accepted.");
                } else if (!ui.guidance_displayed) {
                    try ui.notice(ui.context, "Guidance accepted.");
                }
            },
            .compact => {
                if (th.summaryJob() != null) {
                    try ui.notice(ui.context, "Already summarizing history.");
                    return null;
                }
                try self.submit(th, .{ .compact = .{ .timestamp = ts, .keep_recent_tokens = th.settings.limits.keep_recent_tokens } });
                try ui.notice(ui.context, "Compaction requested.");
            },
            .cancel => {
                const out = try self.control(th, if (th.currentTurn()) |turn|
                    .{ .cancel = .{ .turn = turn, .timestamp = ts } }
                else if (th.summaryJob()) |job|
                    .{ .cancel_compaction = .{ .id = job.first_id orelse job.ticket.id, .timestamp = ts } }
                else
                    return null);
                if (out.len == 0) return null;
                return out;
            },
        }
        return null;
    }

    fn pollModel(self: *Driver, th: *kernel.Thread) !?[]const Output {
        const ui = self.controls orelse return null;
        const poll = ui.poll orelse return null;
        const action = try poll(ui.context) orelse return null;
        return self.handleControl(th, ui, action, null, null);
    }

    fn streamModel(self: *Driver, th: *kernel.Thread, a: A, request: Request) ![]const Output {
        var buffer: [16]provider.Fragment = undefined;
        var drained: usize = 0;
        var feed: ModelFeed = .{ .io = self.io, .arena = a, .queue = .init(&buffer) };
        var future = try self.io.concurrent(ModelFeed.run, .{ &feed, self, request });
        defer _ = future.cancel(self.io) catch {};
        while (true) {
            // A continuous stream may never empty. Give a queued command
            // one turn per buffer, even while the producer is backpressured.
            if (drained == buffer.len) {
                drained = 0;
                if (try self.pollModel(th)) |out| return out;
            }
            feed.ready.reset();
            var next: [1]provider.Fragment = undefined;
            const n = feed.queue.get(self.io, &next, 0) catch |err| switch (err) {
                error.Closed => break,
                error.Canceled => return err,
            };
            if (n == 0) {
                if (self.controls) |ui| {
                    if (try self.wait(th, ui, &feed.ready, null, null)) |out| return out;
                } else try feed.ready.wait(self.io);
                continue;
            }
            drained += 1;
            const data: @FieldType(core.ModelEvent, "data") = switch (next[0]) {
                inline else => |value, tag| @unionInit(@FieldType(core.ModelEvent, "data"), @tagName(tag), value),
            };
            const out = try th.step(.{ .model_event = .{ .ticket = request.ticket, .timestamp = now(self.io), .data = data } });
            if (out.len == 0) continue;
            if (out.len != 1 or out[0] != .event or (out[0].event != .message_start and out[0].event != .message_update)) return out;
            try self.notify(out[0].event);
        }
        // The final, partial buffer may itself have queued a control from
        // an observer. Process it before accepting the terminal snapshot.
        if (drained != 0) {
            if (try self.pollModel(th)) |out| return out;
        }
        return self.deliver(th, a, try future.await(self.io));
    }

    fn perform(self: *Driver, th: *kernel.Thread, a: A, task: Task, jobs: *std.ArrayList(Job)) ![]const Output {
        if (task == .model and task.model.purpose == .conversation)
            return self.streamModel(th, a, task.model);
        var done: Io.Event = .unset;
        const input = if (self.controls) |ui| blk: {
            var future = try self.io.concurrent(Task.run, .{ task, self, a, &done });
            defer _ = future.cancel(self.io) catch {};
            if (try self.wait(th, ui, &done, task, jobs)) |out| {
                if (task != .tool) return out;
                // A running tool still owes a result after cancellation.
                // Stop queued siblings before delivering that result.
                var revoked = false;
                for (out) |item| switch (item) {
                    .event => |ev| try self.notify(ev),
                    .effect => |e| {
                        if (e != .cancel) return error.UnexpectedEffect;
                        if (std.meta.eql(e.cancel, task.tool.call.ticket)) revoked = true else revoke(jobs, e.cancel);
                    },
                };
                if (!revoked) return error.MissingAction;
                break :blk future.cancel(self.io) catch |err| switch (err) {
                    error.Canceled => Input{ .tool_result = .{ .ticket = task.tool.call.ticket, .timestamp = now(self.io), .status = .interrupted, .output = &.{} } },
                    else => return err,
                };
            }
            break :blk try future.await(self.io);
        } else try task.run(self, a, null);
        return self.deliver(th, a, input);
    }

    fn deliver(self: *Driver, th: *kernel.Thread, a: A, input: Input) ![]const Output {
        if (input == .model_event) {
            self.last_failure = if (input.model_event.data.finished.failure) |failure| .{ .kind = failure.kind, .message = @tagName(failure.kind), .status = failure.status } else null;
        }
        // Consume completed host discoveries at a serial boundary. Published
        // script snapshots and the current model attempt stay unchanged.
        if (self.external) |ext| if (ext.refresh) |refresh| try refresh(ext.context);
        if (input == .tool_result) {
            if (input.tool_result.image_bytes) |bytes| {
                if (self.disk) |d| try d.saveImage(a, bytes);
            }
        }
        return th.step(input);
    }

    pub fn drive(self: *Driver, th: *kernel.Thread, initial: []const Output, additional: ?kernel.Prompt) !void {
        if (self.notifying) return error.Busy;
        var completed: [tools.Reads.limit]*Reads.Worker = undefined;
        var pool: Reads = .{ .completed = .init(&completed) };
        defer pool.deinit(self.io);
        var jobs: std.ArrayList(Job) = .empty;
        defer {
            for (jobs.items) |*j| j.arena.deinit();
            jobs.deinit(self.gpa);
        }
        try jobs.ensureTotalCapacity(self.gpa, 16);
        var out = initial;
        var extra = additional;
        var extra_rejected = false;
        var retried_binding = false;
        var compact_failure: ?anyerror = null;
        self.last_failure = null;
        while (true) {
            var scratch = Arena.init(self.gpa);
            defer scratch.deinit();
            const a = scratch.allocator();
            var next: ?Input = null;
            var task: ?Task = null;
            for (out) |item| switch (item) {
                .event => |ev| {
                    try self.notify(ev);
                    switch (ev) {
                        .input_rejected => |failure| return switch (failure.kind) {
                            .discovery => error.DiscoveryFailed,
                            .input_too_large => error.InputTooLarge,
                            else => error.InputRejected,
                        },
                        .compaction_end => |status| compact_failure = switch (status) {
                            .completed => null,
                            .cancelled => error.CompactionCancelled,
                            .failed => error.CompactionFailed,
                        },
                        .turn_end => |end| switch (end.status) {
                            .completed => {},
                            .cancelled => return error.TurnCancelled,
                            .failed => return error.TurnFailed,
                        },
                        else => {},
                    }
                },
                .effect => |e| switch (e) {
                    .commit, .load => {
                        if (next != null) return error.UnexpectedEffect;
                        next = try self.storageInput(a, e);
                    },
                    .tool, .discover, .hook => {
                        if (jobs.items.len >= 16) return error.QueueFull;
                        jobs.appendAssumeCapacity(try Job.init(self.gpa, e));
                    },
                    .cancel => |ticket| if (!pool.cancel(self.io, ticket)) revoke(&jobs, ticket),
                    .model, .timer => {
                        if (next != null or task != null) return error.UnexpectedEffect;
                        task = if (e == .timer) .{ .timer = e.timer } else .{ .model = if (self.controls != null or e.model.purpose == .conversation or extra != null) try snapshot(a, e.model) else e.model };
                    },
                },
            };
            if (!th.hasPendingCommit() and th.currentTurn() != null and extra != null) {
                // The rejection belongs to the additional prompt. Finish the
                // current turn's outstanding effects before returning it.
                self.submit(th, .{ .prompt = extra.? }) catch |err| switch (err) {
                    error.InputRejected => extra_rejected = true,
                    else => return err,
                };
                extra = null;
            }
            if (next) |input| {
                out = try th.step(input);
                continue;
            }
            if (task) |work| {
                out = try self.perform(th, a, work, &jobs);
                continue;
            }
            try pool.fill(self, th, &jobs);
            if (pool.count > 0 and (jobs.items.len == 0 or jobs.items[0].action != .discover)) {
                out = try pool.receive(self, th, a);
            } else if (jobs.items.len > 0) {
                var job = jobs.orderedRemove(0);
                defer job.arena.deinit();
                switch (job.action) {
                    .hook => |hook| out = try self.perform(th, a, .{ .hook = hook }, &jobs),
                    .discover => |q| out = try th.step(.{ .discovered = try self.runDiscovery(th.caps.env orelse return error.MissingEnvironment, a, q) }),
                    .tool => |call| {
                        if (!job.cancelled and th.available().lookup(call.name, true) == null) {
                            out = try th.step(.{ .tool_result = .{ .ticket = call.ticket, .status = .failed, .timestamp = now(self.io), .output = &.{}, .diagnostics = &.{.{ .severity = .@"error", .code = "unavailable", .message = "Disabled before execution." }} } });
                        } else if (job.cancelled) {
                            out = try th.step(.{ .tool_result = .{ .ticket = call.ticket, .status = .cancelled, .timestamp = now(self.io), .output = &.{} } });
                        } else {
                            const env = if (th.caps.env) |env| if (self.controls != null) try env.clone(a) else env else null;
                            out = try self.perform(th, a, .{ .tool = .{ .call = call, .env = env, .builtin = th.caps.catalog.find(call.name) != null } }, &jobs);
                        }
                    },
                }
            } else if (extra) |p| {
                extra = null;
                out = try th.step(.{ .prompt = p });
            } else {
                if (th.pendingBinding()) |missing| {
                    if (th.isOffline(missing.name) and !retried_binding) {
                        retried_binding = true;
                        if (self.external) |ext| if (ext.reconnect) |reconnect| try reconnect(ext.context);
                    }
                    const current = th.pendingBinding() orelse return error.MissingAction;
                    if (th.isOffline(current.name)) return error.ToolBindingUnavailable;
                    out = try th.step(.{ .resume_binding = .{ .ticket = current.ticket, .timestamp = now(self.io) } });
                    continue;
                }
                if (th.status() != .idle) return error.MissingAction;
                if (extra_rejected) return error.InputRejected;
                if (compact_failure) |failure| {
                    if (th.history().len > 0 and th.history()[th.history().len - 1].data == .usage) return failure;
                }
                return;
            }
        }
    }
};
