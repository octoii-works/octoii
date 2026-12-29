//! Paid, opt-in OpenRouter probe. No user files, shell or credentials in model input.
const std = @import("std");
const oct = @import("octoii");
const base = "https://openrouter.ai/api/v1";
const target = "deepseek/deepseek-v4.1-flash-1214";

const NativeRun = struct {
    updates: usize = 0,
    calls: usize = 0,
    requests: usize = 0,

    pub fn commit(_: *@This(), _: std.mem.Allocator, _: oct.Commit) !oct.CommitReceipt {
        return error.UnexpectedCommit;
    }
    pub fn load(_: *@This(), _: std.mem.Allocator, _: oct.Load) !oct.Loaded {
        return error.UnexpectedLoad;
    }
    fn observe(ptr: *anyopaque, e: oct.Event) !void {
        const self: *@This() = @ptrCast(@alignCast(ptr));
        switch (e) {
            .message_update => |update| {
                if (update.delta.part == .arguments) return error.PrivateUpdate;
                if (update.delta.part == .text) self.updates += 1;
            },
            .step_start => {
                self.requests += 1;
                if (self.requests > 6) return error.RequestLimit;
            },
            .tool_start => self.calls += 1,
            else => {},
        }
    }

    fn run(self: *@This(), th: *oct.Thread, io: std.Io, gpa: std.mem.Allocator, provider: oct.Provider) !void {
        var driver: oct.NativeDriver = .{ .gpa = gpa, .io = io, .model = provider, .store = oct.Store.init(self), .observer = .{ .context = self, .event = observe } };
        const start = try th.step(.{ .prompt = .{ .timestamp = 1, .content = &.{.{ .text = .{ .text = "Use read on example.txt, then reply with only the exact code value." } }} } });
        try driver.drive(th, start, null);
        if (self.calls == 0 or self.updates == 0 or th.status() != .idle) return error.MissingStream;
        const last = th.context.items[th.context.items.len - 1];
        for (last.assistant.content) |part| {
            if (part == .text and std.mem.find(u8, part.text.text, "kestrel-921") != null) {
                std.debug.print("PASS: native driver, {d} requests, {d} tools, {d} public text updates\n", .{ self.requests, self.calls, self.updates });
                return;
            }
        }
        return error.WrongAnswer;
    }
};

const Counter = struct {
    bytes: usize = 0,
    fn observe(ctx: *anyopaque, text: []const u8) !void {
        const self: *Counter = @ptrCast(@alignCast(ctx));
        self.bytes += text.len;
    }
};

pub fn main(init: std.process.Init) !void {
    const io = init.io;
    const a = init.arena.allocator();
    const home = init.environ_map.get("HOME") orelse return error.MissingHome;
    var dir = try std.Io.Dir.openDirAbsolute(io, home, .{});
    defer dir.close(io);
    const data = try dir.readFileAlloc(io, ".octoii/auth.json", a, .limited(256 * 1024));
    const credentials = try oct.Credentials.fromJson(a, data, "openrouter");
    try credentials.validate(base);
    const cfg = try std.json.parseFromSliceLeaky(std.json.Value, a, try dir.readFileAlloc(io, ".octoii/config.json", a, .limited(256 * 1024)), .{});
    if (cfg != .object) return error.InvalidConfig;
    const model_name = cfg.object.get("model") orelse return error.MissingModel;
    if (model_name != .string) return error.InvalidConfig;
    const ref = try oct.ModelRef.parse(model_name.string);
    if (!std.mem.eql(u8, ref.provider, "openrouter") or !std.mem.eql(u8, ref.id, target)) return error.UnexpectedModel;
    const providers = cfg.object.get("providers") orelse return error.MissingProvider;
    if (providers != .object) return error.InvalidConfig;
    const selected = providers.object.get("openrouter") orelse return error.MissingProvider;
    if (selected != .object) return error.InvalidConfig;
    const endpoint = selected.object.get("baseUrl") orelse return error.MissingEndpoint;
    if (endpoint != .string or !std.mem.eql(u8, endpoint.string, base)) return error.UnexpectedEndpoint;
    const capacity = selected.object.get("contextWindow") orelse return error.MissingWindow;
    if (capacity != .integer or capacity.integer <= 0) return error.InvalidConfig;
    const window = std.math.cast(u32, capacity.integer) orelse return error.InvalidConfig;
    const mode = init.environ_map.get("OCTOII_LIVE_CASE") orelse "responses";
    const chat = std.mem.eql(u8, mode, "completions");
    const snapshot = std.mem.eql(u8, mode, "snapshot");
    const compact = std.mem.eql(u8, mode, "compact");
    const code = std.mem.eql(u8, mode, "code");
    const native = std.mem.eql(u8, mode, "native");
    if (!native and !code and !compact and !chat and !snapshot and !std.mem.eql(u8, mode, "responses")) return error.UnknownCase;
    var client: std.http.Client = .{ .allocator = init.gpa, .io = io };
    defer client.deinit();
    var adapter: oct.HttpProvider = .{ .client = &client, .credentials = credentials, .definition = .{ .id = "openrouter", .base_url = base, .models = &.{.{ .id = target, .context_window = window }} } };
    if (chat) adapter.definition.protocol = .completions;
    adapter.streaming = !snapshot;
    var fs: oct.MemoryFS = .{ .gpa = init.gpa };
    defer fs.deinit();
    const env: oct.ExecutionEnv = .{ .fs = fs.interface("fixture"), .cwd = "/project" };
    try env.fs.write.?(env.fs.context, io, "/project/example.txt", "colour=bleu\ncode=kestrel-921\n");
    if (compact) try env.fs.write.?(env.fs.context, io, "/project/AGENTS.md", "Preserve the exact code value in any task handoff.");
    const external = oct.ToolDefinition{ .name = "fixture.lookup", .description = "Get the code for this fixture. Takes an empty object and returns a string.", .input_schema = try std.json.parseFromSliceLeaky(std.json.Value, a, "{\"type\":\"object\",\"properties\":{}}", .{}) };
    var th = try oct.Thread.init(init.gpa, .{ .external_tools = if (code) &.{external} else &.{}, .model = ref, .context_window = window, .source = try adapter.source(a, ref), .model_options = .{ .max_output_tokens = 1024 }, .env = if (code) null else env, .id = oct.ThreadId.init(42, 1) });
    defer th.deinit();
    const provider = adapter.interface();
    if (native) {
        var run: NativeRun = .{};
        return run.run(&th, io, init.gpa, provider);
    }
    var count: Counter = .{};
    var requests: usize = 0;
    var reads: usize = 0;
    var found = false;
    var matched = false;
    var wrote = false;
    var observed_edit = false;
    for ([_][]const u8{
        if (code) "Use execute to discover the fixture namespace with search. Call its lookup tool exactly once. Store the returned string under key code with store(), return it, and reply only with the code." else if (chat) "Use glob to find *.txt files in the current directory. Use grep to locate the code= line in those files. Use write to create result.txt containing the exact code alone. Reply only with that code." else "Use read to open example.txt. Then use edit to change only bleu to blue. Use read again to verify. Reply with only the code from the file.",
        if (code) "Use execute again to load the code from key code with load(), then delete that key with store(key, undefined). Return the loaded string and reply only with the code." else "What was the code from the previous task? Answer with the exact code only, without calling tools.",
    }, 0..) |task, turn| {
        const input: oct.Input = .{ .prompt = .{ .timestamp = turn * 60 + 1, .content = &.{.{ .text = .{ .text = task } }} } };
        var outputs: []const oct.Output = if (turn == 1 and compact) blk: {
            const summary = (try th.step(.{ .compact = .{ .timestamp = 60, .keep_recent_tokens = 0 } }))[2].effect.model;
            if (summary.tools.len != 0 or summary.purpose != .summary) return error.InvalidSummaryRequest;
            const response = try provider.generate(a, summary, null);
            if (response.failure) |fault| std.debug.print("summary failed {s}, HTTP {?d}, {s}\n", .{ @tagName(fault.kind), fault.status, fault.message });
            // Deliver two inputs while the summary response is still in flight.
            const ticket = summary.ticket;
            const receipt = (try th.step(input))[1].event.input_accepted;
            const guide = try th.step(.{ .prompt = .{ .timestamp = 62, .content = &.{.{ .text = .{ .text = "Use the handoff only. Do not open files." } }} } });
            if (guide[1].event.input_accepted.turn != receipt.turn) return error.WrongTurn;
            const end = try th.step(.{ .model_event = .{ .ticket = ticket, .timestamp = 63, .data = .{ .finished = response } } });
            if (end[1].event.compaction_end != .completed or th.context.items.len != 2) return error.SummaryFailed;
            std.debug.print("summary published, total tokens {?d}\n", .{if (response.usage) |u| u.total else null});
            break :blk end;
        } else try th.step(input);
        var finished = false;
        var replies: std.ArrayList(oct.Input) = .empty;
        for (0..160) |n| {
            for (outputs) |item| switch (item) {
                .effect => |effect| switch (effect) {
                    .model => |req| {
                        if (compact and turn == 1 and (req.items.len != 3 or req.items[0] != .user or !std.mem.startsWith(u8, req.items[0].user.content[0].text.text, "<summary>"))) return error.InvalidProjection;
                        if (requests >= 10) return error.RequestLimit;
                        requests += 1;
                        const result = try provider.generate(a, req, .{ .context = &count, .text = Counter.observe });
                        if (result.failure) |failure| {
                            std.debug.print("attempt {d}: {s}, HTTP {?d}, {s}\n", .{ requests, @tagName(failure.kind), failure.status, failure.message });
                        }
                        std.debug.print("request {d}: {s}, total tokens {?d}\n", .{ requests, @tagName(result.status), if (result.usage) |u| u.total else null });
                        try replies.append(a, .{ .model_event = .{ .ticket = req.ticket, .timestamp = 10 + n, .data = .{ .finished = result } } });
                    },
                    .discover => |request| {
                        var reply = try oct.discover(env, io, a, request, 10 + n);
                        reply.binding = try a.dupe(u8, reply.binding);
                        try replies.append(a, .{ .discovered = reply });
                    },
                    .tool => |call| {
                        if (code) {
                            if (turn != 0 or reads != 0 or !std.mem.eql(u8, call.name, external.name)) return error.UnexpectedTool;
                            reads += 1;
                            try replies.append(a, .{ .tool_result = .{ .ticket = call.ticket, .timestamp = 10 + n, .status = .completed, .output = &.{.{ .text = .{ .text = "kestrel-921" } }} } });
                            continue;
                        }
                        if (compact and turn == 1) return error.UnexpectedTool;
                        const result = try oct.executeTool(env, io, a, call, 10 + n);
                        if (result.status == .completed) {
                            if (std.mem.eql(u8, call.name, "read")) reads += 1;
                            if (std.mem.eql(u8, call.name, "glob")) found = true;
                            if (std.mem.eql(u8, call.name, "grep")) matched = true;
                            if (std.mem.eql(u8, call.name, "write")) wrote = true;
                            if (std.mem.eql(u8, call.name, "edit")) observed_edit = true;
                        }
                        std.debug.print("tool {s}: {s}\n", .{ call.name, @tagName(result.status) });
                        try replies.append(a, .{ .tool_result = result });
                    },
                    .timer => |timer| {
                        try io.sleep(.fromMilliseconds(@intCast(timer.due_ms - (9 + n))), .awake);
                        try replies.append(a, .{ .wake = .{ .ticket = timer.ticket, .timestamp = timer.due_ms } });
                    },
                    else => return error.UnexpectedEffect,
                },
                .event => |event| if (event == .turn_end) {
                    if (event.turn_end.status != .completed) return error.TurnFailed;
                    const history = th.history();
                    const content = history[history.len - 2].data.message.assistant.content;
                    var match = false;
                    for (content) |part| if (part == .text and std.mem.find(u8, part.text.text, "kestrel-921") != null) {
                        match = true;
                    };
                    if (!match) return error.WrongAnswer;
                    finished = true;
                },
            };
            if (finished) break;
            if (replies.items.len == 0) return error.MissingAction;
            outputs = try th.step(replies.orderedRemove(0));
        }
        if (!finished) return error.MissingTurnEnd;
        if (code) {
            if (reads != 1 or !std.mem.eql(u8, th.code_store, if (turn == 0) "{\"code\":\"kestrel-921\"}" else "{}")) return error.WrongStore;
        } else if (turn == 0 and chat) {
            if (!found or !matched or !wrote) return error.MissingTools;
            const bytes = try env.fs.readAll(io, a, "/project/result.txt", 1024);
            if (!std.mem.eql(u8, std.mem.trim(u8, bytes, " \r\n"), "kestrel-921")) return error.WrongWrite;
        } else if (turn == 0) {
            if (reads < 2 or !observed_edit) return error.MissingTools;
            if (!std.mem.eql(u8, try env.fs.readAll(io, a, "/project/example.txt", 1024), "colour=blue\ncode=kestrel-921\n")) return error.WrongEdit;
        }
    }
    if (!snapshot and count.bytes == 0) return error.MissingStream;
    std.debug.print("PASS: {s}, two turns, verified changes, recall, {d} streamed bytes\n", .{ mode, count.bytes });
}
