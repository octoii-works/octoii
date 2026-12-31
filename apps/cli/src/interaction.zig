//! The worker owns each request until the foreground editor releases it.
//! Only the foreground touches the terminal. A cancelled worker must join an
//! editor that already claimed the question before retiring its arena.
const std = @import("std");
const api = @import("octoii_mcp").Elicitation;
const Io = std.Io;
const A = std.mem.Allocator;
const Text = []const u8;
const system_opener = if (@import("builtin").os.tag == .macos) "/usr/bin/open" else "/usr/bin/xdg-open";

pub const Pending = struct {
    question: api.Question,
    arena: A,
    claimed: bool = false,
    cancelled: Io.Event = .unset,
    answer: api.Answer = .cancel,
};

pub const Inbox = struct {
    opener: Text = system_opener,
    mutex: Io.Mutex = .init,
    condition: Io.Condition = .init,
    pending: ?*Pending = null,

    pub fn handler(self: *Inbox, io: Io) api.Handler {
        const available = if (Io.Dir.accessAbsolute(io, self.opener, .{ .execute = true })) |_| true else |_| false;
        return .{ .context = self, .ask = ask, .url = available };
    }

    fn ask(ctx: *anyopaque, io: Io, arena: A, question: api.Question) !api.Answer {
        const self: *Inbox = @ptrCast(@alignCast(ctx));
        var request: Pending = .{ .question = question, .arena = arena };
        {
            try self.mutex.lock(io);
            defer self.mutex.unlock(io);
            if (self.pending != null) return error.Busy;
            self.pending = &request;
            while (self.pending != null) {
                self.condition.wait(io, &self.mutex) catch |err| {
                    if (self.pending != null and !request.claimed) self.pending = null;
                    request.cancelled.set(io);
                    while (self.pending != null) self.condition.waitUncancelable(io, &self.mutex);
                    return err;
                };
            }
        }
        if (question.mode == .url and request.answer == .accept) {
            try io.checkCancel();
            var child = std.process.spawn(io, .{
                .argv = &.{ self.opener, question.mode.url.url },
                .stdin = .ignore,
                .stdout = .ignore,
                .stderr = .ignore,
            }) catch return .cancel;
            defer child.kill(io);
            const term = try child.wait(io);
            if (term != .exited or term.exited != 0) return .cancel;
        }
        return request.answer;
    }

    pub fn claim(self: *Inbox, io: Io) ?*Pending {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        const item = self.pending orelse return null;
        if (item.claimed) return null;
        item.claimed = true;
        return item;
    }

    pub fn release(self: *Inbox, io: Io) void {
        self.mutex.lockUncancelable(io);
        defer self.mutex.unlock(io);
        self.pending = null;
        self.condition.signal(io);
    }
};

fn write(io: Io, bytes: Text) !void {
    try Io.File.stdout().writeStreamingAll(io, bytes);
}

// Print protocol text as a single escaped value. Never render a URL's path,
// query, fragment or opaque elicitation ID.
fn show(io: Io, a: A, value: anytype) !void {
    try write(io, try std.json.Stringify.valueAlloc(a, value, .{ .escape_unicode = true }));
    try write(io, "\n");
}

pub fn present(editor: anytype, request: *Pending) !api.Answer {
    var scratch = std.heap.ArenaAllocator.init(editor.gpa);
    defer scratch.deinit();
    const a = scratch.allocator();
    const io = editor.io;
    const q = request.question;
    try write(io, "\r\x1b[2KMCP server ");
    try show(io, a, q.server);
    if (q.mode == .url) {
        try write(io, "Open HTTPS destination ");
        try show(io, a, q.mode.url.host);
        try write(io, "Type open to launch the browser, decline to refuse, or Esc to cancel.\n");
        const choice = try editor.response("MCP choice: ", &request.cancelled) orelse return .cancel;
        if (editor.pasted) return .cancel;
        if (std.mem.eql(u8, choice, "open")) return .{ .accept = null };
        return if (std.mem.eql(u8, choice, "decline")) .decline else .cancel;
    }
    try show(io, a, q.message);
    try show(io, a, q.mode.form);
    try write(io, "Enter a JSON object. Never provide secrets or payment information. Type decline to refuse or Esc to cancel.\n");
    for (0..8) |_| {
        var attempt = std.heap.ArenaAllocator.init(editor.gpa);
        defer attempt.deinit();
        const line = try editor.response("MCP form: ", &request.cancelled) orelse return .cancel;
        if (!editor.pasted and std.mem.eql(u8, line, "decline")) return .decline;
        const value = q.parseAnswer(attempt.allocator(), line) catch |err| switch (err) {
            error.OutOfMemory => return err,
            else => {
                try write(io, "Invalid form response. Check the fields and try again.\n");
                continue;
            },
        };
        try write(io, "Review your response for ");
        try show(io, a, q.server);
        try show(io, attempt.allocator(), value);
        const choice = try editor.response("MCP send / edit / decline: ", &request.cancelled) orelse return .cancel;
        if (editor.pasted) return .cancel;
        if (std.mem.eql(u8, choice, "decline")) return .decline;
        if (std.mem.eql(u8, choice, "edit")) continue;
        if (!std.mem.eql(u8, choice, "send")) return .cancel;
        const bytes = try std.json.Stringify.valueAlloc(attempt.allocator(), value, .{});
        return .{ .accept = try q.parseAnswer(request.arena, bytes) };
    }
    return .cancel;
}

test "cancelling a claimed question waits until the editor releases it" {
    const t = std.testing;
    const io = t.io;
    var inbox: Inbox = .{};
    const question = api.Question{
        .server = "test",
        .ticket = .{ .id = @fromBackingInt(1) },
        .id = .{ .integer = 1 },
        .message = "test",
        .mode = .{ .form = .{ .object = .empty } },
    };
    const Editor = struct {
        fn hold(box: *Inbox, started: *Io.Event) !void {
            while (box.claim(t.io) == null) try t.io.sleep(.fromMilliseconds(1), .awake);
            defer box.release(t.io);
            started.set(t.io);
            try box.pending.?.cancelled.wait(t.io);
            // A late editor submission must not escape the cancelled worker.
            box.pending.?.answer = .{ .accept = .{ .object = .empty } };
        }
    };
    var started: Io.Event = .unset;
    var worker = try io.concurrent(Inbox.ask, .{ &inbox, io, t.allocator, question });
    defer _ = worker.cancel(io) catch {};
    var editor = try io.concurrent(Editor.hold, .{ &inbox, &started });
    defer _ = editor.cancel(io) catch {};
    try started.wait(io);
    try t.expectError(error.Canceled, worker.cancel(io));
    try editor.await(io);
    try t.expect(inbox.pending == null);
}

test "URL consent launches the opener once and cannot complete an interrupted MCP call" {
    if (@import("builtin").os.tag == .windows or @import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const oct = @import("octoii_core");
    const mcp = @import("octoii_mcp");
    const t = std.testing;
    const io = t.io;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    {
        const file = try tmp.dir.createFile(io, "open", .{ .permissions = .fromMode(0o700) });
        defer file.close(io);
        try file.writeStreamingAll(io, "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$0.log\"\n");
    }
    var inbox: Inbox = .{ .opener = try tmp.dir.realPathFileAlloc(io, "open", a) };
    const script =
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        \\read -r line || exit
        \\echo '{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","tools":[{"name":"visit","inputSchema":{"type":"object"}}]}}'
        \\id=3
        \\for action in decline cancel accept; do
        \\  read -r line || exit
        \\  echo '{"jsonrpc":"2.0","id":'$id',"result":{"resultType":"input_required","inputRequests":{"go":{"method":"elicitation/create","params":{"mode":"url","message":"Visit","url":"https://example.invalid/task?key=test"}}}}}'
        \\  read -r line || exit
        \\  case "$line" in *'"go":{"action":"'$action'"}'*) ;; *) exit 1;; esac
        \\  echo "$action" >> replies
        \\  if [ "$action" = accept ]; then exit; fi
        \\  id=$((id+1))
        \\  echo '{"jsonrpc":"2.0","id":'$id',"result":{"resultType":"complete","content":[{"type":"text","text":"closed"}]}}'
        \\  id=$((id+1))
        \\done
    ;
    const config = try std.json.Stringify.valueAlloc(a, .{ .mcpServers = .{ .demo = .{
        .command = "/bin/sh",
        .args = &[_]Text{ "-c", script },
        .cwd = try tmp.dir.realPathFileAlloc(io, ".", a),
    } } }, .{});
    var client = try mcp.Client.init(a, t.allocator, io, config);
    defer client.deinit();
    client.handler = inbox.handler(io);
    try t.expect(client.handler.?.url);
    const base = std.process.Environ.Map.init(a);
    try client.connect(io, &base);
    const invoke: oct.Invocation = .{ .name = "demo.visit", .ticket = .{ .id = @fromBackingInt(1) }, .arguments = .{ .object = .empty } };
    for ([_]api.Answer{ .decline, .cancel, .{ .accept = null } }) |answer| {
        var worker = try io.concurrent(mcp.Client.call, .{ &client, io, a, invoke, 11 });
        defer _ = worker.cancel(io) catch {};
        for (0..2000) |_| {
            if (inbox.claim(io)) |pending| {
                defer inbox.release(io);
                try t.expectEqualStrings("example.invalid", pending.question.mode.url.host);
                try t.expectError(error.FileNotFound, tmp.dir.access(io, "open.log", .{}));
                pending.answer = answer;
                break;
            }
            try io.sleep(.fromMilliseconds(2), .awake);
        } else return error.MissingQuestion;
        const result = try worker.await(io);
        try t.expectEqual(if (answer == .accept) oct.ToolStatus.interrupted else oct.ToolStatus.completed, result.status);
    }
    try t.expectEqualStrings("https://example.invalid/task?key=test\n", try tmp.dir.readFileAlloc(io, "open.log", a, .limited(128)));
    try t.expectEqualStrings("decline\ncancel\naccept\n", try tmp.dir.readFileAlloc(io, "replies", a, .limited(128)));
}
