//! Native CLI. The kernel owns ordering, recovery and tool admission.
const std = @import("std");
const oct = @import("octoii_core");
const ext = @import("octoii_extensions");
const host = @import("octoii_host");
const mcp = @import("octoii_mcp");
const acp = @import("octoii_acp");
const acp_mcp = @import("acp_mcp.zig");
const acp_client = @import("acp_client.zig");
const cli = @import("cli.zig");
const terminal = @import("terminal.zig");
const oauth_login = @import("login.zig");
const cfg = host.config;
const now = host.driver.now;
const Io = std.Io;
const Dir = Io.Dir;
const A = std.mem.Allocator;
const Text = []const u8;
const eq = std.mem.eql;
const limit = 1024 * 1024;

fn newId(io: Io) oct.ThreadId {
    var bytes: [10]u8 = undefined;
    io.random(&bytes);
    return oct.ThreadId.init(@intCast(now(io)), @truncate(std.mem.readInt(u80, &bytes, .little)));
}

const Saved = struct {
    id: oct.ThreadId,
    updated: u64,
    fn newer(_: void, l: Saved, r: Saved) bool {
        return if (l.updated == r.updated) @backingInt(l.id) > @backingInt(r.id) else l.updated > r.updated;
    }
};
fn saved(io: Io, a: A, dir: Dir, id: oct.ThreadId, cwd: Text) !Saved {
    const folder = try dir.openDir(io, &id.hex(), .{ .follow_symlinks = false });
    defer folder.close(io);
    const workspace = try cfg.readOptional(a, io, folder, "workspace");
    if (!eq(u8, workspace, cwd)) return error.ThreadNotFound;
    const data = try folder.readFileAlloc(io, "state.json", a, .limited(6 * 1024 * 1024));
    const state = try oct.decodeState(a, data);
    if (state.id != id) return error.WrongThread;
    return .{ .id = id, .updated = state.updated_at };
}
fn choose(init: std.process.Init, threads: Dir, cwd: Text, reader: *Io.Reader, pick: bool) !oct.ThreadId {
    var iter = threads.iterate();
    var ids: std.ArrayList(Saved) = .empty;
    defer ids.deinit(init.gpa);
    while (try iter.next(init.io)) |entry| {
        if (entry.kind != .directory) continue;
        const id = oct.ThreadId.parse(entry.name) catch continue;
        var arena = std.heap.ArenaAllocator.init(init.gpa);
        defer arena.deinit();
        const item = saved(init.io, arena.allocator(), threads, id, cwd) catch |err| switch (err) {
            error.ThreadNotFound, error.FileNotFound => continue,
            else => return err,
        };
        try ids.append(init.gpa, item);
    }
    if (ids.items.len == 0) return error.NoThreads;
    std.mem.sort(Saved, ids.items, {}, Saved.newer);
    if (!pick) return ids.items[0].id;
    var buf: [128]u8 = undefined;
    for (ids.items, 1..) |item, i| try cli.write(init.io, try std.fmt.bufPrint(&buf, "{d}. {s}\n", .{ i, &item.id.hex() }));
    var picker: terminal.Editor = .{ .io = init.io, .gpa = init.gpa, .reader = reader };
    defer picker.deinit();
    const selection = (try picker.readLine("Thread number: ")) orelse return error.NoSelection;
    const index = try std.fmt.parseInt(usize, selection.text, 10);
    if (index == 0 or index > ids.items.len) return error.NoSelection;
    return ids.items[index - 1].id;
}

const App = struct {
    init: std.process.Init,
    cwd: Text,
    home: Text,
    root: Text,
    user: Dir,
    threads: Dir,
    client: *std.http.Client,
    fs: *host.NativeFS,
    reporter: *cli.Reporter,
    options: cli.Options,
    editor: ?*terminal.Editor,
    project_digest: ?[32]u8 = null,

    // The CLI flag accepts only the document present at startup. A tool
    // editing it cannot implicitly launch new commands on reload or resume.
    fn projectMcp(self: *App, a: A, dir: Dir) !?mcp.Client.Project {
        if (!self.options.project_mcp or eq(u8, self.root, self.home)) return null;
        const bytes = try cfg.readOptional(a, self.init.io, dir, ".octoii/mcp.json");
        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(bytes, &digest, .{});
        if (self.project_digest) |accepted| {
            if (!eq(u8, &accepted, &digest)) return error.ProjectMcpChanged;
        } else self.project_digest = digest;
        return .{ .root = self.root, .bytes = bytes };
    }
};

const Session = struct {
    app: *App,
    arena: std.heap.ArenaAllocator,
    images: std.heap.ArenaAllocator,
    disk: *host.DiskStore,
    log_dir: Dir,
    shell: host.NativeShell = undefined,
    next_binding: oct.ModelBinding,
    next_compaction: ?oct.ModelBinding,
    tools_enabled: bool,
    thread: oct.Thread,
    guidance_cursor: ?host.DiskStore.GuidanceCursor,
    driver: host.Driver,
    config: cfg.Config,
    mcp: mcp.Client,
    heuristics: ext.heuristics.FileStore,
    heuristics_enabled: bool = false,
    heuristic_defs: []const oct.ToolDefinition = &.{},
    attempted: bool,
    refresh: host.CredentialRefresh,

    fn observe(ctx: *anyopaque, e: oct.Event) !void {
        const self: *Session = @ptrCast(@alignCast(ctx));
        try cli.Reporter.event(self.app.reporter, e);
        const control = self.thread.settings.control;
        if (e == .compaction_end and e.compaction_end == .completed and control.low_returns == @TypeOf(control).low_return_limit)
            try self.app.reporter.notice("Automatic compaction paused for this turn. The last three summaries saved too little space.");
    }

    fn loadImage(ctx: *anyopaque, hex: Text) !Text {
        const self: *Session = @ptrCast(@alignCast(ctx));
        return self.disk.readAttachment(self.images.allocator(), .image, hex);
    }

    fn adapter(self: *Session, choice: cfg.Choice) host.HttpProvider {
        return .{ .client = self.app.client, .definition = choice.provider, .streaming = choice.streaming, .images = .{ .context = self, .load = loadImage } };
    }

    fn binding(self: *Session, a: A, choice: cfg.Choice) !oct.ModelBinding {
        const http = self.adapter(choice);
        const protocol = choice.def.protocol orelse choice.provider.protocol;
        return .{
            .ref = choice.ref,
            .source = try http.source(a, choice.ref),
            .context_window = choice.def.context_window,
            .max_output_tokens = choice.def.max_output_tokens,
            .options = .{ .reasoning = self.config.reasoning },
            .images = if (!choice.def.image_input) .none else if (protocol == .completions) .user else .all,
        };
    }

    fn summaryBinding(self: *Session, a: A, choice: cfg.Choice) !oct.ModelBinding {
        var result = try self.binding(a, choice);
        result.options = .{};
        return result;
    }

    fn resolve(ctx: *anyopaque, a: A, ref: oct.ModelRef) !oct.Provider {
        const self: *Session = @ptrCast(@alignCast(ctx));
        const choice = try self.config.lookup(ref);
        const http = try a.create(host.HttpProvider);
        http.* = self.adapter(choice);
        const file: cfg.FileCredentials = .{ .store = .{ .io = self.app.init.io, .dir = self.app.user }, .client = self.app.client };
        http.credentials = try choice.resolveCredentials(a, null, file, self.app.init.environ_map);
        return http.interface();
    }

    fn reasoning(self: *Session, a: A, arg: Text) !void {
        const io = self.app.init.io;
        const choice = try self.config.lookup(self.thread.settings.model);
        if (arg.len == 0) {
            if (!choice.supportsReasoning()) return cli.write(io, "This model does not support reasoning selection.\n");
            const level = if (self.thread.settings.model_options.reasoning) |value| @tagName(value) else "model default";
            const inherited = self.thread.settings.config.reasoning == null;
            return cli.write(io, try std.fmt.allocPrint(a, "Reasoning {s}{s}\nLevels  off minimal low medium high xhigh max default\n", .{ level, if (inherited) " (inherited)" else "" }));
        }
        const clear = eq(u8, arg, "default");
        if (!clear and !choice.supportsReasoning()) return error.UnsupportedReasoning;
        const level = if (clear) null else std.meta.stringToEnum(oct.Reasoning, arg) orelse return error.InvalidReasoning;
        try self.driver.configure(&self.thread, .{ .timestamp = now(io), .reasoning = level, .clear = if (clear) &.{.reasoning} else &.{} });
        try cli.write(io, if (clear) "Reasoning preference cleared.\n" else "Reasoning preference saved.\n");
    }

    fn selectModel(ctx: *anyopaque, name: Text) !void {
        const self: *Session = @ptrCast(@alignCast(ctx));
        const inherit = eq(u8, name, "default");
        const choice = try self.config.select(if (inherit) null else name);
        if (self.thread.settings.config.reasoning != null and !choice.supportsReasoning()) return error.UnsupportedReasoning;
        if (choice.def.tools != self.tools_enabled) return error.ToolSetMismatch;
        var scratch = std.heap.ArenaAllocator.init(self.app.init.gpa);
        defer scratch.deinit();
        const a = scratch.allocator();
        _ = try resolve(self, a, choice.ref);
        try self.driver.configure(&self.thread, .{
            .timestamp = now(self.app.init.io),
            .binding = try self.binding(a, choice),
            .inherit = inherit,
        });
        self.app.options.model = null;
    }

    fn auth(self: *Session, a: A, login: bool, name: Text) !void {
        const app = self.app;
        const io = app.init.io;
        const id = if (name.len == 0) self.thread.settings.model.provider else name;
        const choice = for (self.config.choices) |item| {
            if (eq(u8, item.provider.id, id)) break item;
        } else return error.UnknownProvider;
        defer if (choice.oauth != null) self.refresh.wake();
        if (!login) {
            try cfg.updateCredentials(a, io, app.user, choice, null);
            if (choice.oauth != null) return cli.write(io, "Local OAuth credentials removed.\n");
            const inherited = if (choice.environmentKey()) |key| app.init.environ_map.get(key) != null else false;
            return cli.write(io, if (inherited) "Local key removed. Environment credentials remain available.\n" else "Local key removed.\n");
        }
        if (choice.oauth != null) return oauth_login.run(a, app.client, app.user, app.editor.?, choice.target());
        if (choice.anonymous) return error.AuthenticationDisabled;
        if (!std.mem.startsWith(u8, choice.provider.base_url, "https://")) return error.InsecureEndpoint;
        try cli.write(io, try cli.safe(a, try std.fmt.allocPrint(a, "API key for {s} ({s}), hidden: ", .{ id, choice.provider.base_url })));
        var key: [4096]u8 = undefined;
        defer std.crypto.secureZero(u8, &key);
        const secret = (try app.editor.?.secret(&key)) orelse return cli.write(io, "Login cancelled.\n");
        try cfg.updateCredentials(a, io, app.user, choice, secret);
        try cli.write(io, "API key saved.\n");
    }

    fn mcpAuth(self: *Session, a: A, login: bool, name: Text) !void {
        const app = self.app;
        const io = app.init.io;
        const target = try self.mcp.oauthTarget(name);
        defer self.refresh.wake();
        if (login) {
            try oauth_login.run(a, app.client, app.user, app.editor.?, target);
        } else {
            const store: host.CredentialStore = .{ .dir = app.user, .io = io };
            try store.logout(a, name, true);
            try cli.write(io, "Local MCP credentials removed.\n");
        }
        try self.mcp.resetAuth(name, login, io, app.init.environ_map);
    }

    fn external(ctx: *anyopaque, io: Io, a: A, call: oct.Invocation, timestamp: u64) !oct.ToolResult {
        const self: *Session = @ptrCast(@alignCast(ctx));
        if (self.heuristics_enabled and std.mem.startsWith(u8, call.name, ext.heuristics.namespace ++ ".")) {
            return ext.heuristics.call(self.heuristics.interface(), io, a, call, timestamp);
        }
        return mcp.Client.call(&self.mcp, io, a, call, timestamp);
    }

    fn idle(ctx: *anyopaque) !void {
        const self: *Session = @ptrCast(@alignCast(ctx));
        try self.mcp.pollIdle();
        try self.publishTools();
    }

    fn refreshTools(ctx: *anyopaque) !void {
        const self: *Session = @ptrCast(@alignCast(ctx));
        try self.mcp.poll();
        try self.publishTools();
    }

    fn publishTools(self: *Session) !void {
        if (!self.mcp.changed) return;
        var visible: std.ArrayList(oct.ToolDefinition) = .empty;
        defer visible.deinit(self.app.init.gpa);
        for (self.heuristic_defs) |tool| if (self.config.enabled(tool.name)) try visible.append(self.app.init.gpa, tool);
        for (self.mcp.definitions) |tool| {
            if (self.heuristics_enabled and std.mem.startsWith(u8, tool.name, ext.heuristics.namespace ++ ".")) continue;
            if (self.config.enabled(tool.name)) try visible.append(self.app.init.gpa, tool);
        }
        var offline: [16]Text = undefined;
        try self.thread.replaceBindings(visible.items, self.mcp.offlineNamespaces(&offline));
        self.mcp.changed = false;
    }

    fn savedInstructions(a: A, gpa: A, disk: *host.DiskStore, id: oct.ThreadId) !?Text {
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const s = scratch.allocator();
        const loaded = disk.load(s, .{ .id = id, .ticket = .{ .id = @fromBackingInt(1) } }) catch return null;
        if (loaded.result != .snapshot) return null;
        for (loaded.result.snapshot.segments) |segment| {
            var lines = std.mem.splitScalar(u8, segment, '\n');
            while (lines.next()) |line| {
                if (line.len == 0) continue;
                const entry = std.json.parseFromSliceLeaky(std.json.Value, s, line, .{}) catch continue;
                if (entry != .object) continue;
                const kind = entry.object.get("type") orelse continue;
                if (kind != .string or !eq(u8, kind.string, "message")) continue;
                const m = entry.object.get("message") orelse continue;
                if (m != .object) continue;
                const role = m.object.get("role") orelse continue;
                if (role != .string or !eq(u8, role.string, "system")) continue;
                const content = m.object.get("content") orelse continue;
                if (content == .string) return try a.dupe(u8, content.string);
            }
        }
        return null;
    }

    fn heuristicsCommand(self: *Session, a: A, arg: Text) !void {
        const io = self.app.init.io;
        const store = self.heuristics.interface();
        if (eq(u8, arg, "clear")) {
            try store.clear(io);
            return cli.write(io, "Workspace heuristics cleared.\n");
        }
        if (std.mem.startsWith(u8, arg, "drop ")) {
            const target = std.mem.trim(u8, arg["drop ".len..], " ");
            if (target.len == 0) return cli.write(io, "Use /heuristics, /heuristics drop ID or /heuristics clear.\n");
            _ = store.apply(io, a, &.{.{ .drop = target }}, now(io)) catch |err| switch (err) {
                error.HeuristicNotFound, error.InvalidHeuristicId => return cli.write(io, "Heuristic ID not found.\n"),
                else => return err,
            };
            return cli.write(io, try cli.safe(a, try std.fmt.allocPrint(a, "Dropped {s}.\n", .{target})));
        }
        if (arg.len != 0) return cli.write(io, "Use /heuristics, /heuristics drop ID or /heuristics clear.\n");
        const doc = try store.load(io, a);
        const status = if (self.heuristics_enabled) "enabled" else "disabled (pass --heuristics or set \"heuristics\": true in ~/.octoii/config.json)";
        try cli.write(io, try std.fmt.allocPrint(a, "Heuristics  {s}  ({d}/{d})\n", .{ status, doc.entries.len, ext.heuristics.max_entries }));
        if (doc.entries.len == 0) return cli.write(io, "No heuristics recorded for this workspace.\n");
        for (doc.entries) |item| {
            try cli.write(io, try cli.safe(a, try std.fmt.allocPrint(a, "{s}  {s}\n", .{ item.id, item.text })));
        }
    }

    fn reconnectBinding(ctx: *anyopaque) !void {
        const self: *Session = @ptrCast(@alignCast(ctx));
        try self.reconnect();
    }

    fn reconnect(self: *Session) !void {
        try self.mcp.connect(self.app.init.io, self.app.init.environ_map);
        try refreshTools(self);
    }

    fn open(self: *Session, app: *App, id: oct.ThreadId, resuming: bool, existing: ?*Session, inherited: ?oct.ModelRef) !void {
        const io = app.init.io;
        const gpa = app.init.gpa;
        self.app = app;
        self.guidance_cursor = null;
        self.arena = .init(gpa);
        errdefer self.arena.deinit();
        self.images = .init(gpa);
        errdefer self.images.deinit();
        const a = self.arena.allocator();
        const project = try Dir.openDirAbsolute(io, app.root, .{});
        defer project.close(io);
        const config = try cfg.parse(a, try cfg.readOptional(a, io, app.user, "config.json"), if (eq(u8, app.root, app.home)) "{}" else try cfg.readOptional(a, io, project, ".octoii/config.json"));
        const project_mcp = try app.projectMcp(a, project);
        self.config = config;
        self.next_compaction = if (try config.summary()) |choice| try self.summaryBinding(a, choice) else null;
        if (resuming and existing == null) {
            const dir = app.threads.openDir(io, &id.hex(), .{ .follow_symlinks = false }) catch |err| switch (err) {
                error.FileNotFound => return error.ThreadNotFound,
                else => return err,
            };
            dir.close(io);
        }
        if (existing) |old| self.disk = old.disk else {
            self.disk = try gpa.create(host.DiskStore);
            errdefer gpa.destroy(self.disk);
            self.disk.* = if (resuming) try host.DiskStore.open(io, app.threads, id) else try host.DiskStore.create(io, app.threads, id);
        }
        errdefer if (existing == null) {
            self.disk.deinit();
            gpa.destroy(self.disk);
        };
        var preference: ?oct.ModelRef = inherited;
        var preferred_reasoning: ?oct.Reasoning = null;
        var frozen: ?oct.ModelRef = null;
        var frozen_source: ?Text = null;
        var frozen_summary: ?oct.ModelBinding = null;
        if (resuming) {
            const marker = try cfg.readOptional(a, io, self.disk.dir, "workspace");
            if (!eq(u8, marker, app.cwd)) return error.ThreadNotFound;
            const state = try oct.decodeState(a, try self.disk.dir.readFileAlloc(io, "state.json", a, .limited(6 * 1024 * 1024)));
            if (state.id != id) return error.WrongThread;
            preference = state.config.model;
            preferred_reasoning = state.config.reasoning;
            if (state.execution) |ex| {
                if (!ex.cancelling) {
                    frozen = ex.model;
                    frozen_source = ex.source;
                }
            } else if (state.summary) |job| {
                if (job.reason != .standalone and !job.invalidated) {
                    const target = config.lookup(job.binding.ref) catch return error.UnknownCompactionModel;
                    frozen_summary = try self.summaryBinding(a, target);
                }
            }
        }
        const selected = if (app.options.model == null and preference != null) try config.find(preference.?) else try config.select(app.options.model);
        if (preferred_reasoning != null and !selected.supportsReasoning()) return error.UnsupportedReasoning;
        self.next_binding = try self.binding(a, selected);
        const choice = if (frozen) |ref| try config.lookup(ref) else selected;
        if (choice.def.tools != selected.def.tools) return error.ToolSetMismatch;
        const conversation = try self.binding(a, choice);
        if (frozen != null and !eq(u8, frozen_source orelse return error.BindingMismatch, conversation.source.?))
            return error.BindingMismatch;
        self.tools_enabled = choice.def.tools;
        if (frozen != null or app.options.print) {
            var scratch = std.heap.ArenaAllocator.init(gpa);
            defer scratch.deinit();
            _ = try resolve(self, scratch.allocator(), choice.ref);
        }
        if (!resuming and existing == null) {
            const marker = try self.disk.dir.createFile(io, "workspace", .{ .exclusive = true, .permissions = .fromMode(0o600) });
            defer marker.close(io);
            try marker.writePositionalAll(io, app.cwd, 0);
            try marker.sync(io);
        }
        const outputs = try self.disk.outputDirectory(a);
        self.log_dir = try self.disk.dir.openDir(io, "outputs", .{ .follow_symlinks = false });
        errdefer self.log_dir.close(io);
        var env: oct.ExecutionEnv = .{ .fs = app.fs.interface("local"), .cwd = app.cwd, .root = app.root, .home = app.home, .platform = @tagName(@import("builtin").os.tag) };
        if (app.options.shell and config.enabled("shell") and choice.def.tools) {
            self.shell = try host.NativeShell.init(io, app.init.environ_map, self.log_dir, "local", null);
            self.shell.binding = self.shell.interpreter;
            env.shell = self.shell.interface();
        }
        const use_mcp = choice.def.tools and config.enabled("execute");
        const use_heuristics = app.options.heuristics or config.heuristics;
        self.heuristics = ext.heuristics.FileStore.init(app.user, app.root);
        self.heuristics_enabled = use_heuristics and use_mcp;
        self.heuristic_defs = if (self.heuristics_enabled) try ext.heuristics.definitions(a) else &.{};
        self.mcp = if (use_mcp)
            try mcp.Client.initLayers(a, gpa, io, try cfg.readOptional(a, io, app.user, "mcp.json"), project_mcp)
        else
            try mcp.Client.init(a, gpa, io, "{}");
        errdefer self.mcp.deinit();
        self.mcp.auth_dir = app.user;
        self.mcp.workspace_root = app.root;
        if (app.editor) |editor| {
            self.mcp.handler = editor.inbox.handler(io);
            self.mcp.progress = .{ .context = editor, .emit = terminal.Editor.emitProgress };
        }
        if (existing) |old| try self.mcp.prepareReload(&old.mcp);
        if (use_mcp) try self.mcp.connect(io, app.init.environ_map);
        self.attempted = false;
        self.mcp.changed = false;
        var visible: std.ArrayList(oct.ToolDefinition) = .empty;
        for (self.heuristic_defs) |tool| if (config.enabled(tool.name)) try visible.append(a, tool);
        for (self.mcp.definitions) |tool| {
            if (self.heuristics_enabled and std.mem.startsWith(u8, tool.name, ext.heuristics.namespace ++ ".")) continue;
            if (config.enabled(tool.name)) try visible.append(a, tool);
        }
        var offline: [16]Text = undefined;
        const base_instructions = (@as(oct.ThreadOptions, .{ .id = id, .model = choice.ref })).instructions;
        const instructions = if (resuming) blk: {
            if (existing) |old| break :blk old.thread.settings.instructions;
            if (try savedInstructions(a, gpa, self.disk, id)) |saved_base| break :blk saved_base;
            break :blk if (use_heuristics) try ext.heuristics.renderInstructions(a, base_instructions, try self.heuristics.interface().load(io, a)) else base_instructions;
        } else if (use_heuristics)
            try ext.heuristics.renderInstructions(a, base_instructions, try self.heuristics.interface().load(io, a))
        else
            base_instructions;
        self.thread = try oct.Thread.init(gpa, .{
            .offline_namespaces = self.mcp.offlineNamespaces(&offline),
            .id = id,
            .model = choice.ref,
            .instructions = instructions,
            .context_window = choice.def.context_window,
            .max_output_tokens = choice.def.max_output_tokens,
            .model_options = .{ .reasoning = config.reasoning },
            .source = conversation.source,
            .images = conversation.images,
            .compaction_model = frozen_summary orelse self.next_compaction,
            .env = env,
            .durable = true,
            .output_retention_days = config.output_retention_days,
            .output_directory = outputs,
            .reserve_tokens = config.reserve,
            .keep_recent_tokens = config.keep,
            .code_mode = choice.def.tools,
            .external_tools = visible.items,
            .disabled_tools = if (choice.def.tools) config.disabled else &.{ "read", "write", "edit", "grep", "glob", "shell", "execute" },
        });
        errdefer self.thread.deinit();
        var watches: std.ArrayList(host.CredentialRefresh.Watch) = .empty;
        if (config.oauth_background_refresh) {
            for (config.choices) |item| {
                if (item.oauth == null) continue;
                if (watches.getLastOrNull()) |last| if (eq(u8, last.target.id, item.provider.id)) continue;
                try watches.append(a, .{ .target = item.target() });
            }
            for (self.mcp.servers) |s| if (s.target()) |target| {
                try watches.append(a, .{ .target = target, .enabled = .init(s.enabled) });
            };
        }
        self.refresh = .{ .store = .{ .dir = app.user, .io = io }, .watches = watches.items };
        try self.refresh.start(gpa);
        self.driver = .{ .controls = if (app.editor) |e| e.controls() else null, .external = .{ .context = self, .call = external, .refresh = refreshTools, .reconnect = reconnectBinding }, .io = io, .gpa = gpa, .store = oct.Store.init(self.disk), .disk = self.disk, .models = .{ .context = self, .resolve = resolve, .select = selectModel }, .observer = .{ .context = self, .event = observe }, .skills = app.options.skills or config.skills };
        if (app.editor) |editor| editor.update = null;
        app.reporter.thread = id;
    }

    fn close(self: *Session, release: bool) void {
        self.refresh.stop();
        self.thread.deinit();
        self.mcp.deinit();
        self.log_dir.close(self.app.init.io);
        if (release) {
            self.disk.deinit();
            self.app.init.gpa.destroy(self.disk);
        }
        self.images.deinit();
        self.arena.deinit();
    }

    fn showUnprocessed(self: *Session, a: A, arg: Text) !void {
        const io = self.app.init.io;
        const next = eq(u8, arg, "next");
        if (next and self.guidance_cursor == null) return cli.write(io, "No more guidance. Run /unprocessed to start again.\n");
        const id = if (arg.len == 0 or next) null else oct.EntryId.parse(arg) catch return cli.write(io, "Usage: /unprocessed [next|ID]\n");
        const page = self.disk.unprocessed(self.app.init.gpa, a, .{ .cursor = if (next) self.guidance_cursor else null, .id = id }) catch |err| switch (err) {
            error.InvalidCursor => return cli.write(io, "History changed. Run /unprocessed again.\n"),
            else => return err,
        };
        if (id == null) self.guidance_cursor = page.next;
        if (page.entries.len == 0) return cli.write(io, "No unprocessed guidance found.\n");
        for (page.entries) |row| {
            try cli.write(io, try std.fmt.allocPrint(a, "Entry {d}  ", .{@backingInt(row.id)}));
            var remaining: usize = if (id == null) 160 else limit;
            for (row.data.message.user.content) |block| {
                const raw = if (block == .text) block.text.text else "[image]";
                var n = @min(raw.len, remaining);
                while (n > 0 and n < raw.len and raw[n] & 0xc0 == 0x80) n -= 1;
                const clean = try cli.safe(a, raw[0..n]);
                if (id == null) for (clean) |*b| {
                    if (b.* == '\n' or b.* == '\t') b.* = ' ';
                };
                try cli.write(io, clean);
                if (n < raw.len) {
                    try cli.write(io, "...");
                    break;
                }
                remaining -= n;
            }
            try cli.write(io, "\n");
        }
        if (page.next != null) try cli.write(io, "More guidance: /unprocessed next\n");
    }

    fn run(self: *Session, restore: bool, prompt: ?oct.Prompt) !void {
        const report = self.app.reporter;
        report.turn = null;
        report.unprocessed_count = 0;
        defer _ = self.images.reset(.free_all);
        if (!restore and prompt != null) {
            var scratch = std.heap.ArenaAllocator.init(self.app.init.gpa);
            defer scratch.deinit();
            _ = try resolve(self, scratch.allocator(), self.thread.settings.model);
        }
        if (!restore) {
            if (self.attempted) try self.mcp.reconnectBackground(self.app.init.io, self.app.init.environ_map);
            try refreshTools(self);
        }
        self.attempted = true;
        const initial = if (restore) try self.thread.restoreWithModels(now(self.app.init.io), self.next_binding, self.next_compaction) else if (prompt) |p| try self.thread.step(.{ .prompt = p }) else return;
        try self.drive(initial, if (restore) prompt else null);
    }

    fn drive(self: *Session, initial: []const oct.Output, additional: ?oct.Prompt) !void {
        const report = self.app.reporter;
        self.driver.drive(&self.thread, initial, additional) catch |err| {
            if (err == error.ToolBindingUnavailable) {
                const turn = self.thread.currentTurn() orelse return error.MissingAction;
                try report.start(turn);
                const missing = self.thread.pendingBinding() orelse return error.MissingAction;
                const name = try report.waitingFor(missing.name);
                if (self.app.editor == null) return err;
                const label = try std.fmt.allocPrint(self.app.init.gpa, "Waiting for {s}. Use /mcp reconnect, /mcp disable NAME or /cancel.\n", .{name});
                defer self.app.init.gpa.free(label);
                try cli.write(self.app.init.io, label);
                return;
            }
            if (self.app.editor != null and self.thread.status() == .idle and err == error.TurnCancelled) {
                try cli.write(self.app.init.io, "Turn cancelled.\n");
                if (report.unprocessed_count != 0) try cli.write(self.app.init.io, "Unused guidance is listed in /unprocessed.\n");
                return;
            }
            if (err == error.TurnFailed) if (self.driver.last_failure) |failure| return switch (failure.kind) {
                .quota => error.QuotaExceeded,
                .authentication => error.AuthenticationFailed,
                .network => error.NetworkFailure,
                .protocol => error.ProtocolError,
                .rate_limit => error.RateLimited,
                .context_overflow => error.ContextOverflow,
                else => err,
            };
            return err;
        };
        if (report.turn != null) try report.answer(&self.thread) else if (self.app.options.print) return error.MissingTask;
    }
};

fn changeSession(slot: **Session, line: Text, reader: *Io.Reader) !void {
    const old = slot.*;
    if (old.thread.status() != .idle) return error.Busy;
    const app = old.app;
    const init = app.init;
    const gpa = init.gpa;
    const fork = eq(u8, line, "/fork");
    const reload = eq(u8, line, "/reload");
    const id = if (reload) old.thread.id else if (fork or eq(u8, line, "/new")) newId(init.io) else if (eq(u8, line, "/resume")) try choose(init, app.threads, app.cwd, reader, true) else try oct.ThreadId.parse(std.mem.trim(u8, line[8..], " "));
    if (!reload and id == old.thread.id) return;
    errdefer app.reporter.thread = old.thread.id;
    const next = try gpa.create(Session);
    errdefer gpa.destroy(next);
    const restoring = if (reload) old.thread.store.position.revision != 0 else !fork and !eq(u8, line, "/new");
    try next.open(app, id, restoring, if (reload) old else null, if (fork) old.thread.settings.config.model else null);
    errdefer next.close(!reload);
    if (fork) {
        const out = try next.thread.forkFrom(&old.thread, now(init.io));
        try next.disk.copyImports(old.disk, out[0].effect.commit);
        const observer = next.driver.observer;
        next.driver.observer = null;
        defer next.driver.observer = observer;
        try next.driver.drive(&next.thread, out, null);
    } else if (restoring) try next.run(true, null);
    old.close(!reload);
    gpa.destroy(old);
    slot.* = next;
}

fn refreshLabel(status: host.CredentialRefresh.Status) Text {
    return switch (status) {
        .idle => "",
        .needs_auth => "  needs_auth",
        .retrying => "  OAuth refresh retry pending",
    };
}

fn rootPath(io: Io, cwd: Text, home: Text, a: A) !Text {
    var dir = cwd;
    while (!eq(u8, dir, home)) {
        const git = try std.fs.path.join(a, &.{ dir, ".git" });
        if (Dir.accessAbsolute(io, git, .{})) |_| return dir else |err| if (err != error.FileNotFound) return err;
        dir = std.fs.path.dirname(dir) orelse break;
    }
    return cwd;
}

fn checkConfig(init: std.process.Init) !void {
    const io = init.io;
    const a = init.arena.allocator();
    const home = init.environ_map.get("HOME") orelse return error.MissingHome;
    if (!std.fs.path.isAbsolute(home)) return error.InvalidHome;
    const cwd = try Dir.cwd().realPathFileAlloc(io, ".", a);
    const root = try rootPath(io, cwd, home, a);
    const home_dir = try Dir.openDirAbsolute(io, home, .{});
    defer home_dir.close(io);
    const project = try Dir.openDirAbsolute(io, root, .{});
    defer project.close(io);
    const separate = !eq(u8, home, root);
    var location: Text = "~/.octoii/config.json";
    var field: Text = "";
    errdefer {
        Io.File.stderr().writeStreamingAll(io, location) catch {};
        if (field.len != 0) {
            Io.File.stderr().writeStreamingAll(io, " -> ") catch {};
            Io.File.stderr().writeStreamingAll(io, field) catch {};
        }
        Io.File.stderr().writeStreamingAll(io, ": ") catch {};
    }
    const user_dir = home_dir.openDir(io, ".octoii", .{ .follow_symlinks = false }) catch |err| switch (err) {
        error.FileNotFound => null,
        else => return err,
    };
    defer if (user_dir) |dir| dir.close(io);
    if (user_dir) |dir| if ((try dir.stat(io)).permissions.toMode() & 0o077 != 0) return error.InsecureHome;
    const user = if (user_dir) |dir| try cfg.readOptional(a, io, dir, "config.json") else "{}";
    _ = try cfg.parseChecked(a, user, "{}", &field);
    location = ".octoii/config.json (project)";
    const local = if (separate) try cfg.readOptional(a, io, project, ".octoii/config.json") else "{}";
    const config = try cfg.parseChecked(a, user, local, &field);
    location = "config.json (effective model)";
    if (config.selected != null) _ = try config.select(null);
    field = "compaction.model";
    _ = try config.summary();
    field = "";
    location = "~/.octoii/mcp.json";
    const servers = if (user_dir) |dir| try cfg.readOptional(a, io, dir, "mcp.json") else "{}";
    try mcp.Client.checkConfig(a, servers, null, &field);
    location = ".octoii/mcp.json (project)";
    const overlay = if (separate) try cfg.readOptional(a, io, project, ".octoii/mcp.json") else "{}";
    try mcp.Client.checkConfig(a, servers, .{ .root = root, .bytes = overlay }, &field);
    try cli.write(io, "Configuration valid. No credentials checked or services started.\n");
}

fn runAcp(init: std.process.Init, opts: cli.Options) !void {
    const io = init.io;
    const a = init.arena.allocator();
    const home = init.environ_map.get("HOME") orelse return error.MissingHome;
    if (!std.fs.path.isAbsolute(home)) return error.InvalidHome;
    const home_dir = try Dir.openDirAbsolute(io, home, .{});
    defer home_dir.close(io);
    const user = try home_dir.createDirPathOpen(io, ".octoii", .{ .permissions = .fromMode(0o700), .open_options = .{ .follow_symlinks = false } });
    defer user.close(io);
    if ((try user.stat(io)).permissions.toMode() & 0o077 != 0) return error.InsecureHome;
    const threads = try user.createDirPathOpen(io, "threads", .{ .permissions = .fromMode(0o700), .open_options = .{ .iterate = true, .follow_symlinks = false } });
    defer threads.close(io);

    const user_cfg = try cfg.readOptional(a, io, user, "config.json");
    const config = try cfg.parse(a, user_cfg, "{}");

    var http_client: std.http.Client = .{ .allocator = init.gpa, .io = io };
    defer http_client.deinit();

    var stdio: acp.StdioTransport = undefined;
    stdio.initStdio(io);

    var mcp_bridge: acp_mcp.Bridge = .{
        .gpa = init.gpa,
        .user_dir = user,
        .environ_map = init.environ_map,
    };

    var agent = acp.Agent.init(.{
        .gpa = init.gpa,
        .io = io,
        .transport = stdio.transport(),
        .user_dir = user,
        .threads_dir = threads,
        .home = home,
        .environ_map = init.environ_map,
        .config = config,
        .http_client = &http_client,
        .allow_shell = opts.shell,
        .skills = opts.skills,
        .heuristics = opts.heuristics,
        .model_override = opts.model,
        .permission_mode = if (opts.approval) .prompt else .auto,
        .mcp_bridge = mcp_bridge.interface(),
    });
    defer agent.deinit();
    try agent.serve();
}

fn run(init: std.process.Init, args: []const Text, report: *cli.Reporter) !void {
    const io = init.io;
    const a = init.arena.allocator();
    if (args.len == 1 and (eq(u8, args[0], "--help") or eq(u8, args[0], "--version"))) return cli.write(io, if (eq(u8, args[0], "--help")) cli.help else "octoii 0.1.0-dev\n");
    if (args.len == 1 and eq(u8, args[0], "--list-providers")) {
        inline for (oct.provider_presets) |preset| {
            try cli.write(io, preset.id ++ "\t" ++ @tagName(preset.protocol) ++ "\t" ++ preset.base_url ++ "\n");
        }
        return;
    }
    if (args.len == 1 and eq(u8, args[0], "--check-config")) return checkConfig(init);
    const opts = try cli.parse(args);
    if (opts.acp) return runAcp(init, opts);
    if (opts.connect) return acp_client.run(init, opts);
    report.verbose = opts.verbose;
    report.interactive = !opts.print;
    const tty = try Io.File.stdin().isTty(io);
    if (!opts.print and (!tty or !try Io.File.stdout().isTty(io))) return error.InteractiveTerminalRequired;
    const buffer = try a.alloc(u8, limit + 1);
    var input = Io.File.stdin().readerStreaming(io, buffer);
    const task = opts.task orelse "";
    if (task.len > limit) return error.InputTooLarge;
    const pipe = if (!tty) try input.interface.allocRemaining(a, .limited(limit - task.len)) else "";
    var blocks: [2]oct.Content = undefined;
    var count: usize = 0;
    for ([_]Text{ task, pipe }) |text| if (text.len != 0) {
        if (!std.unicode.utf8ValidateSlice(text)) return error.InvalidInput;
        blocks[count] = .{ .text = .{ .text = text } };
        count += 1;
    };
    const resume_existing = opts.latest or opts.id != null or opts.pick;
    if (opts.print and count == 0 and !resume_existing) return error.MissingTask;
    const home = init.environ_map.get("HOME") orelse return error.MissingHome;
    if (!std.fs.path.isAbsolute(home)) return error.InvalidHome;
    const cwd = try Dir.cwd().realPathFileAlloc(io, ".", a);
    const home_dir = try Dir.openDirAbsolute(io, home, .{});
    defer home_dir.close(io);
    const user = try home_dir.createDirPathOpen(io, ".octoii", .{ .permissions = .fromMode(0o700), .open_options = .{ .follow_symlinks = false } });
    defer user.close(io);
    if ((try user.stat(io)).permissions.toMode() & 0o077 != 0) return error.InsecureHome;
    const threads = try user.createDirPathOpen(io, "threads", .{ .permissions = .fromMode(0o700), .open_options = .{ .iterate = true, .follow_symlinks = false } });
    defer threads.close(io);
    var client: std.http.Client = .{ .allocator = init.gpa, .io = io };
    defer client.deinit();
    var fs: host.NativeFS = .{};
    var editor: terminal.Editor = .{ .reporter = report, .io = io, .gpa = init.gpa, .reader = &input.interface };
    defer editor.deinit();
    const raw = if (!opts.print) try terminal.Raw.start(io) else null;
    defer if (raw) |mode| mode.stop(io);
    var app = App{ .editor = if (opts.print) null else &editor, .init = init, .cwd = cwd, .home = home, .root = try rootPath(io, cwd, home, a), .user = user, .threads = threads, .fs = &fs, .reporter = report, .client = &client, .options = opts };
    const id = opts.id orelse if (resume_existing) try choose(init, threads, cwd, &input.interface, opts.pick) else newId(io);
    var session = try init.gpa.create(Session);
    {
        errdefer init.gpa.destroy(session);
        try session.open(&app, id, resume_existing, null, null);
    }
    defer {
        session.close(true);
        init.gpa.destroy(session);
    }
    const p: ?oct.Prompt = if (count == 0) null else .{ .timestamp = now(io), .content = blocks[0..count] };
    try session.run(resume_existing, p);
    if (opts.print) return;
    try cli.write(io, "Octoii   /help for commands\n");
    while (true) {
        const entry = blk: {
            editor.idle = .{ .context = session, .tick = Session.idle };
            defer editor.idle = null;
            break :blk (try editor.readLine("> ")) orelse break;
        };
        const line = std.mem.trim(u8, entry.text, " \t\r");
        if (line.len == 0) continue;
        if (entry.pasted or line[0] != '/') {
            session.run(false, .{ .timestamp = now(io), .content = &.{.{ .text = .{ .text = line } }} }) catch |err| {
                if (session.thread.status() != .idle) return err;
                _ = try report.fail(err);
            };
            continue;
        }
        if (eq(u8, line, "/exit") or eq(u8, line, "/quit")) break;
        if (eq(u8, line, "/help")) {
            try cli.write(io, "/new  /resume [id]  /fork  /gc  /context  /compact  /heuristics [drop ID|clear]  /model [provider/model|default]  /reasoning [level|default]  /mcp [reconnect|enable NAME|disable NAME|login NAME|logout NAME]  /cancel  /login [provider]  /logout [provider]  /reload  /unprocessed [next|ID]  /exit\nEnter sends or steers, Shift+Enter inserts a newline, Esc cancels. Ctrl+C clears first, Ctrl+D exits, Ctrl+O toggles tool details.\n");
            continue;
        }
        var scratch = std.heap.ArenaAllocator.init(init.gpa);
        defer scratch.deinit();
        const temp = scratch.allocator();
        const login = eq(u8, line, "/login") or std.mem.startsWith(u8, line, "/login ");
        if (login or eq(u8, line, "/logout") or std.mem.startsWith(u8, line, "/logout ")) {
            session.auth(temp, login, std.mem.trim(u8, line[if (login) @as(usize, 6) else 7..], " ")) catch |err| {
                _ = try report.fail(err);
            };
            continue;
        }
        if (eq(u8, line, "/cancel")) {
            if (session.thread.pendingBinding() == null) {
                try cli.write(io, "No waiting tool.\n");
                continue;
            }
            try session.drive(try session.thread.step(.{ .cancel = .{ .turn = session.thread.currentTurn().?, .timestamp = now(io) } }), null);
            continue;
        }
        if (eq(u8, line, "/mcp") or std.mem.startsWith(u8, line, "/mcp ")) {
            const enable = std.mem.startsWith(u8, line, "/mcp enable ");
            const sign_in = std.mem.startsWith(u8, line, "/mcp login ");
            if (sign_in or std.mem.startsWith(u8, line, "/mcp logout ")) {
                const name = std.mem.trim(u8, line[if (sign_in) @as(usize, 11) else 12..], " ");
                session.mcpAuth(temp, sign_in, name) catch |err| {
                    _ = try report.fail(err);
                    continue;
                };
            } else if (enable or std.mem.startsWith(u8, line, "/mcp disable ")) {
                const name = std.mem.trim(u8, line[if (enable) @as(usize, 12) else 13..], " ");
                session.mcp.setEnabled(name, enable, io, init.environ_map) catch |err| {
                    _ = try report.fail(err);
                    continue;
                };
                session.refresh.enableMcp(name, enable);
            } else if (eq(u8, line, "/mcp reconnect")) {
                try session.reconnect();
            } else if (!eq(u8, line, "/mcp")) {
                try cli.write(io, "Use /mcp, /mcp reconnect, /mcp enable NAME, /mcp disable NAME, /mcp login NAME or /mcp logout NAME.\n");
                continue;
            }
            try Session.idle(session);
            if (session.thread.pendingBinding()) |binding| {
                if (!eq(u8, line, "/mcp") and !session.thread.isOffline(binding.name)) try session.drive(&.{}, null);
            }
            if (session.mcp.servers.len == 0) try cli.write(io, "No MCP servers configured.\n");
            for (session.mcp.servers) |s| {
                const status: Text = if (!s.enabled) "disabled" else if (s.connected) "connected" else if (s.pending != null) "connecting" else if (s.needsAuth()) "needs_auth" else if (s.failure != null) "failed" else "disconnected";
                const logs = s.logs.summary(io);
                const renewal = if (s.enabled and s.connected) session.refresh.status(s.name, true) else .idle;
                try cli.write(io, try std.fmt.allocPrint(temp, "{s}  {s}  {d} tools{s}{s}{s}{s}{s}{s}\n", .{
                    try cli.safe(temp, s.name),
                    status,
                    if (s.connected) s.defs.len else 0,
                    if (s.connected and s.resources_enabled) "  resources" else "",
                    if (s.connected and s.pending != null) "  refreshing" else "",
                    if (s.project) "  project" else "",
                    refreshLabel(renewal),
                    if (logs.count > 0) try std.fmt.allocPrint(temp, "  logs {d} (highest {s})", .{ logs.count, @tagName(logs.highest) }) else "",
                    if (s.failure) |err| try std.fmt.allocPrint(temp, "  {s}", .{@errorName(err)}) else "",
                }));
            }
            continue;
        }
        if (eq(u8, line, "/heuristics") or std.mem.startsWith(u8, line, "/heuristics ")) {
            session.heuristicsCommand(temp, std.mem.trim(u8, line["/heuristics".len..], " ")) catch |err| {
                _ = try report.fail(err);
            };
            continue;
        }
        if (eq(u8, line, "/unprocessed") or std.mem.startsWith(u8, line, "/unprocessed ")) {
            session.showUnprocessed(temp, std.mem.trim(u8, line["/unprocessed".len..], " ")) catch |err| {
                _ = try report.fail(err);
            };
            continue;
        }
        if (eq(u8, line, "/reasoning") or std.mem.startsWith(u8, line, "/reasoning ")) {
            session.reasoning(temp, std.mem.trim(u8, line["/reasoning".len..], " ")) catch |err| {
                if (session.thread.status() != .idle) return err;
                _ = try report.fail(err);
            };
            continue;
        }
        if (std.mem.startsWith(u8, line, "/model ")) {
            Session.selectModel(session, std.mem.trim(u8, line[7..], " ")) catch |err| {
                if (session.thread.status() != .idle) return err;
                _ = try report.fail(err);
                continue;
            };
            try cli.write(io, "Model selected for the next request.\n");
            continue;
        }
        if (eq(u8, line, "/model")) {
            for (session.config.choices) |choice| try cli.write(io, try cli.safe(temp, try std.fmt.allocPrint(temp, "{s}/{s}  {d} tokens{s}\n", .{ choice.ref.provider, choice.ref.id, choice.def.context_window, refreshLabel(session.refresh.status(choice.ref.provider, false)) })));
            continue;
        }
        if (eq(u8, line, "/new") or eq(u8, line, "/fork") or eq(u8, line, "/reload") or eq(u8, line, "/resume") or std.mem.startsWith(u8, line, "/resume ")) {
            changeSession(&session, line, &input.interface) catch |err| {
                _ = try report.fail(err);
                continue;
            };
            try cli.write(io, try std.fmt.allocPrint(temp, "Thread {s}\n", .{&session.thread.id.hex()}));
            continue;
        }
        if (eq(u8, line, "/gc")) {
            const removed = session.disk.collectOutputs(init.gpa, session.thread.store.position, now(io)) catch |err| {
                _ = try report.fail(err);
                continue;
            };
            const abandoned = host.DiskStore.collectAbandoned(io, app.threads, app.cwd) catch |err| {
                _ = try report.fail(err);
                continue;
            };
            try cli.write(io, try std.fmt.allocPrint(temp, "Removed {d} expired output files and {d} abandoned Thread directories.\n", .{ removed, abandoned }));
            continue;
        }
        if (eq(u8, line, "/compact")) {
            _ = Session.resolve(session, temp, session.thread.summaryBinding().ref) catch |err| {
                _ = try report.fail(err);
                continue;
            };
            const out = session.thread.step(.{ .compact = .{ .timestamp = now(io), .keep_recent_tokens = session.thread.settings.limits.keep_recent_tokens } }) catch |err| switch (err) {
                error.SummaryStepTooLarge => {
                    _ = try report.fail(err);
                    continue;
                },
                error.NothingToCompact => {
                    try cli.write(io, "No completed steps to summarize.\n");
                    continue;
                },
                else => return err,
            };
            report.turn = null;
            report.unprocessed_count = 0;
            defer _ = session.images.reset(.free_all);
            session.driver.drive(&session.thread, out, null) catch |err| {
                if (session.thread.status() != .idle) return err;
                switch (err) {
                    error.CompactionCancelled => try cli.write(io, "Compaction cancelled.\n"),
                    error.TurnCancelled => try cli.write(io, "Turn cancelled.\n"),
                    else => _ = try report.fail(err),
                }
                continue;
            };
            if (report.turn != null) try report.answer(&session.thread) else try cli.write(io, "History summarized.\n");
            continue;
        }
        if (eq(u8, line, "/context")) {
            var buf: [6200]u8 = undefined;
            const th = &session.thread;
            try cli.write(io, try cli.safe(temp, try std.fmt.bufPrint(&buf, "{s}  {s}/{s}  {d} messages  {d} token window  {?d} reported tokens\n", .{ &th.id.hex(), th.settings.model.provider, th.settings.model.id, th.store.context.items.len, th.settings.limits.context_window.?, th.store.usage.total })));
            if (th.settings.compaction_model) |target| {
                try cli.write(io, try cli.safe(temp, try std.fmt.bufPrint(&buf, "Summary model  {s}/{s}  {d} token window\n", .{ target.ref.provider, target.ref.id, target.context_window.? })));
            }
            continue;
        }
        try cli.write(io, "Unknown command. Use /help.\n");
    }
}

pub fn main(init: std.process.Init) !u8 {
    const a = init.arena.allocator();
    var it = try init.minimal.args.iterateAllocator(a);
    defer it.deinit();
    _ = it.next();
    var args: std.ArrayList(Text) = .empty;
    var report: cli.Reporter = .{ .io = init.io, .gpa = init.gpa };
    defer report.deinit();
    var literal = false;
    while (it.next()) |arg| {
        if (eq(u8, arg, "--")) literal = true;
        if (!literal and eq(u8, arg, "--json")) report.json = true;
        try args.append(a, arg);
    }
    run(init, args.items, &report) catch |err| return report.fail(err);
    return 0;
}

test {
    _ = cli;
    _ = terminal;
    _ = oauth_login;
}
