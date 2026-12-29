//! Terminal-only projections of borrowed events. No raw JSON or provider data
//! is retained, even when details are enabled.
const std = @import("std");
const oct = @import("octoii");
const Text = []const u8;
const Json = std.json.Value;
const Writer = std.Io.Writer;
const Result = @FieldType(oct.Message, "tool_result");
const eq = std.mem.eql;
const redacted = "[redacted]";

fn field(value: Json, key: Text) Json {
    if (value != .object) return .null;
    return value.object.get(key) orelse .null;
}

fn string(value: Json, key: Text) Text {
    const v = field(value, key);
    return if (v == .string) v.string else "";
}

// Each untrusted field occupies at most one line. Decode before clipping so
// multibyte text stays intact and encoded C1 controls cannot reach the TTY.
fn preview(buf: []u8, source: Text) Text {
    std.debug.assert(buf.len >= redacted.len);
    const prefix = source[0..@min(source.len, buf.len + 16)];
    for ([_]Text{ "authorization", "bearer ", "api_key", "api-key", "apikey", "password", "secret=", "token=", "cookie:", "private key", "auth.json", ".env" }) |marker| {
        if (std.ascii.findIgnoreCase(prefix, marker) != null) {
            @memcpy(buf[0..redacted.len], redacted);
            return buf[0..redacted.len];
        }
    }
    const limit = if (source.len > buf.len) buf.len - 3 else source.len;
    var i: usize = 0;
    var n: usize = 0;
    while (i < limit) {
        const rest = source[i..];
        const size = std.unicode.utf8ByteSequenceLength(rest[0]) catch 1;
        const unit = rest[0..@min(size, rest.len)];
        if (i + unit.len > limit) break;
        const cp = if (unit.len == size and (size > 1 or unit[0] < 128)) std.unicode.utf8Decode(unit) catch 0 else 0;
        const bytes = switch (cp) {
            0...31, 127...159, 0x061c, 0x200e, 0x200f, 0x2028...0x202e, 0x2066...0x2069 => " ",
            else => unit,
        };
        @memcpy(buf[n..][0..bytes.len], bytes);
        n += bytes.len;
        i += unit.len;
    }
    if (i < source.len) {
        @memcpy(buf[n..][0..3], "...");
        n += 3;
    }
    return buf[0..n];
}

fn Snippet(comptime capacity: usize) type {
    return struct {
        buf: [capacity]u8 = undefined,
        len: usize = 0,

        fn init(raw: Text) @This() {
            var s: @This() = .{};
            s.len = preview(&s.buf, raw).len;
            return s;
        }

        fn text(self: *const @This()) Text {
            return self.buf[0..self.len];
        }
    };
}

const Call = struct {
    id: oct.CallId,
    name: Snippet(48) = .{},
    argument: Snippet(256) = .{},
    edit: ?struct { before: Snippet(96), after: Snippet(96), count: usize, clipped: bool } = null,
    started: ?u64 = null,
    elapsed: ?u64 = null,
    attempt: u32 = 1,
    children: usize = 0,
    unsuccessful: usize = 0,

    fn init(tool: oct.ToolCall) Call {
        var c: Call = .{ .id = tool.id, .name = .init(tool.name) };
        const args = tool.arguments;
        const path = string(args, "path");
        var buf: [64]u8 = undefined;
        const arg = if (eq(u8, tool.name, "execute"))
            std.fmt.bufPrint(&buf, "{d} bytes of code", .{string(args, "code").len}) catch unreachable
        else if (eq(u8, tool.name, "shell"))
            string(args, "command")
        else if (eq(u8, tool.name, "grep") or eq(u8, tool.name, "glob"))
            string(args, "pattern")
        else
            path;
        c.argument = .init(arg);
        if (eq(u8, c.argument.text(), redacted)) return c;
        const edits = field(args, "edits");
        if (eq(u8, tool.name, "edit") and edits == .array and edits.array.items.len != 0) {
            const first = edits.array.items[0];
            const old = string(first, "old");
            const new = string(first, "new");
            // Preserve a little context without letting a long, unchanged
            // prefix push the actual change out of both preview lines.
            var offset = (std.mem.findDiff(u8, old, new) orelse return c) -| 24;
            while (offset > 0 and old[offset] & 0xc0 == 0x80) offset -= 1;
            c.edit = .{
                .before = .init(old[offset..]),
                .after = .init(new[offset..]),
                .count = edits.array.items.len,
                .clipped = offset != 0,
            };
        }
        return c;
    }

    fn label(self: *const Call, w: *Writer, expanded: bool) !void {
        if (self.name.len == 0) return w.print("#{d}", .{@backingInt(self.id)});
        try w.writeAll(self.name.text());
        var short: [80]u8 = undefined;
        if (self.argument.len != 0) try w.print(" {s}", .{if (expanded) self.argument.text() else preview(&short, self.argument.text())});
    }

    fn outcome(self: *const Call, w: *Writer, status: oct.ToolStatus) !void {
        try w.print("  {s} {s}", .{ self.name.text(), @tagName(status) });
        if (self.elapsed) |ms| try w.print(" ({d} ms)", .{ms});
        if (self.children != 0) {
            try w.print(" · {d} child call{s}", .{ self.children, if (self.children == 1) "" else "s" });
            if (self.unsuccessful != 0) try w.print(", {d} unsuccessful", .{self.unsuccessful});
        }
        try w.writeByte('\n');
        if (status == .completed) if (self.edit) |diff| {
            const prefix: Text = if (diff.clipped) "..." else "";
            try w.print("    - {s}{s}\n    + {s}{s}\n", .{ prefix, diff.before.text(), prefix, diff.after.text() });
            if (diff.count > 1) try w.print("    ... {d} more\n", .{diff.count - 1});
        };
    }
};

const Detail = struct {
    call: Call,
    status: oct.ToolStatus,
    diagnostic: Snippet(192) = .{},
    output: Snippet(768) = .{},
    diff: Snippet(256) = .{},

    fn init(call: Call, result: Result) Detail {
        var d: Detail = .{ .call = call, .status = result.status };
        if (eq(u8, call.argument.text(), redacted)) {
            d.output = .init(redacted);
            return d;
        }
        if (result.status == .completed and eq(u8, result.name, "edit")) {
            if (result.details) |details| d.diff = .init(string(details, "diff"));
            // A hook may have changed the requested edit. Prefer the actual result.
            if (d.diff.len != 0) d.call.edit = null;
        }
        for (result.diagnostics) |diag| {
            d.diagnostic = .init(diag.message);
            if (diag.severity == .@"error") break;
        }
        for (result.content) |part| {
            if (part == .text and part.text.text.len == 0) continue;
            d.output = .init(if (part == .image) "[image]" else part.text.text);
            break;
        }
        return d;
    }

    fn body(self: *const Detail, w: *Writer, expanded: bool) !void {
        if (self.diff.len != 0) try w.print("    {s}\n", .{self.diff.text()});
        if (expanded or self.status != .completed) {
            if (self.diagnostic.len != 0) try w.print("    {s}\n", .{self.diagnostic.text()});
            if (self.output.len == 0 or eq(u8, self.output.text(), self.diagnostic.text())) return;
            var short: [192]u8 = undefined;
            if (expanded) {
                try w.print("    {s}\n", .{self.output.text()});
            } else if (self.diagnostic.len == 0) {
                try w.print("    {s}\n", .{preview(&short, self.output.text())});
            }
        }
    }
};

pub const Display = struct {
    thread: ?oct.ThreadId = null,
    // One assistant batch (the provider limit), plus the four most recent
    // results for append-only expansion after the prompt has returned.
    calls: [32]Call = undefined,
    count: usize = 0,
    recent: [4]Detail = undefined,
    kept: usize = 0,
    next: usize = 0,

    fn find(self: *Display, id: oct.CallId) ?*Call {
        for (self.calls[0..self.count]) |*call| if (call.id == id) return call;
        return null;
    }

    fn remember(self: *Display, content: []const oct.AssistantContent) void {
        for (content) |part| {
            if (part != .tool_call or self.find(part.tool_call.id) != null) continue;
            if (self.count == self.calls.len) break;
            self.calls[self.count] = .init(part.tool_call);
            self.count += 1;
        }
    }

    fn parent(self: *Display) ?*Call {
        for (self.calls[0..self.count]) |*call| {
            if (call.started != null and call.elapsed == null and eq(u8, call.name.text(), "execute")) return call;
        }
        return null;
    }

    fn start(self: *Display, ticket: oct.Ticket, now: u64, w: *Writer, expanded: bool) !void {
        const call = self.find(ticket.id) orelse blk: {
            // Only top-level calls are declared in the assistant message.
            if (self.parent()) |p| {
                p.children +|= 1;
                return;
            }
            // Recovery can begin after the assistant entry was published.
            if (self.count == self.calls.len) return;
            self.calls[self.count] = .{ .id = ticket.id };
            self.count += 1;
            break :blk &self.calls[self.count - 1];
        };
        call.started = now;
        call.attempt = ticket.attempt;
        call.elapsed = null;
        try w.writeAll("Running tool ");
        try call.label(w, expanded);
        try w.writeByte('\n');
    }

    fn finish(self: *Display, result: Result, now: u64, w: *Writer, expanded: bool) !void {
        var call: Call = if (self.find(result.call_id)) |known| known.* else .{ .id = result.call_id };
        call.name = .init(result.name);
        if (call.elapsed == null) if (call.started) |start_ms| {
            call.elapsed = now -| start_ms;
        };
        const detail = &self.recent[self.next];
        detail.* = .init(call, result);
        self.next = (self.next + 1) % self.recent.len;
        self.kept = @min(self.kept + 1, self.recent.len);
        try detail.call.outcome(w, result.status);
        try detail.body(w, expanded);
        if (self.find(result.call_id)) |known| {
            self.count -= 1;
            known.* = self.calls[self.count];
        }
    }

    pub fn event(self: *Display, e: oct.Event, now: u64, w: *Writer, expanded: bool) !void {
        switch (e) {
            .turn_start, .turn_end => self.count = 0,
            // execute can start between message_end and committed. A read
            // may end before discovery publishes its result in a later batch.
            .message_end => |end| if (end.message == .assistant) self.remember(end.message.assistant.content),
            .committed => |batch| for (batch.entries) |entry| {
                if (entry.data != .message) continue;
                switch (entry.data.message) {
                    .assistant => |msg| self.remember(msg.content),
                    .tool_result => |result| try self.finish(result, now, w, expanded),
                    else => {},
                }
            },
            .tool_start => |ticket| try self.start(ticket, now, w, expanded),
            .tool_end => |end| {
                if (self.find(end.ticket.id)) |call| {
                    if (call.attempt == end.ticket.attempt) {
                        if (call.started) |start_ms| call.elapsed = now -| start_ms;
                    }
                } else if (self.parent()) |p| {
                    if (end.status != .completed) p.unsuccessful +|= 1;
                }
            },
            else => {},
        }
    }

    pub fn details(self: *const Display, w: *Writer) !void {
        for (0..self.kept) |i| {
            const d = &self.recent[(self.next + self.recent.len - self.kept + i) % self.recent.len];
            try d.call.label(w, true);
            try w.writeByte('\n');
            try d.call.outcome(w, d.status);
            try d.body(w, true);
        }
        for (self.calls[0..self.count]) |*call| {
            if (call.started == null or call.elapsed != null) continue;
            try w.writeAll("Running tool ");
            try call.label(w, true);
            try w.writeByte('\n');
        }
    }
};

const t = std.testing;
const test_id: oct.CallId = @fromBackingInt(5);
const test_ticket: oct.Ticket = .{ .id = test_id };

fn published(display: *Display, msg: oct.Message, out: *Writer, verbose: bool) !void {
    const row: oct.Entry = .{ .id = @fromBackingInt(3), .turn = @fromBackingInt(1), .timestamp = 0, .data = .{ .message = msg } };
    try display.event(.{ .committed = .{ .entries = &.{row}, .position = .{} } }, 900, out, verbose);
}

test "terminal previews preserve complete codepoints, neutralize controls and limit disclosure" {
    var buf: [16]u8 = undefined;
    try t.expectEqualStrings("中文中文...", preview(&buf, "中文中文中文"));
    try t.expectEqualStrings("x      y", preview(&buf, "x\x1b\r\n\u{9b}\u{202e}\xffy"));
    try t.expectEqualStrings("[redacted]", preview(&buf, "Authorization: Bearer sensitive"));
    try t.expectEqualStrings("[redacted]", preview(&buf, "API_KEY=example"));
}

test "assistant arguments outlive the event and edit shows only a concise committed diff" {
    var display: Display = .{};
    var buf: [512]u8 = undefined;
    var w = Writer.fixed(&buf);
    {
        const msg = try oct.Message.decode(t.allocator,
            \\{"role":"assistant","model":"demo/a","content":[{"type":"tool_call","id":"5","name":"edit","arguments":{"path":"file.txt","edits":[{"old":"before","new":"after\nline"},{"old":"a","new":"b"}]}}],"stopReason":"tool_calls"}
        );
        defer msg.deinit();
        try published(&display, msg.value, &w, false);
    }
    try display.event(.{ .tool_start = test_ticket }, 10, &w, false);
    try display.event(.{ .tool_end = .{ .ticket = test_ticket, .status = .completed } }, 23, &w, false);
    try t.expectEqualStrings("Running tool edit file.txt\n", w.buffered());
    try published(&display, .{ .tool_result = .{ .name = "edit", .status = .completed, .call_id = test_id, .content = &.{.{ .text = .{ .text = "Applied 2 edits." } }} } }, &w, false);
    try t.expectEqualStrings("Running tool edit file.txt\n  edit completed (13 ms)\n    - before\n    + after line\n    ... 1 more\n", w.buffered());
    w.end = 0;
    try display.details(&w);
    try t.expect(std.mem.find(u8, w.buffered(), "Applied 2 edits.") != null);
}

test "execute starts before commit and aggregates parallel children without duplicate starts" {
    var display: Display = .{};
    var buf: [512]u8 = undefined;
    var w = Writer.fixed(&buf);
    const msg = try oct.Message.decode(t.allocator,
        \\{"role":"assistant","model":"demo/a","content":[{"type":"tool_call","id":"5","name":"execute","arguments":{"code":"run()"}}],"stopReason":"tool_calls"}
    );
    defer msg.deinit();
    try display.event(.{ .message_end = .{ .id = @fromBackingInt(3), .ticket = .{ .id = @fromBackingInt(2) }, .message = msg.value } }, 890, &w, true);
    try display.event(.{ .tool_start = test_ticket }, 891, &w, true);
    try published(&display, msg.value, &w, true);
    const a: oct.Ticket = .{ .id = @fromBackingInt(6) };
    const b: oct.Ticket = .{ .id = @fromBackingInt(7) };
    try display.event(.{ .tool_start = a }, 901, &w, true);
    try display.event(.{ .tool_start = b }, 902, &w, true);
    try display.event(.{ .tool_end = .{ .ticket = b, .status = .failed } }, 904, &w, true);
    try display.event(.{ .tool_end = .{ .ticket = a, .status = .completed } }, 905, &w, true);
    try display.event(.{ .tool_end = .{ .ticket = test_ticket, .status = .completed } }, 910, &w, true);
    try published(&display, .{ .tool_result = .{ .name = "execute", .status = .completed, .call_id = test_id, .content = &.{.{ .text = .{ .text = "done" } }} } }, &w, true);
    try t.expectEqualStrings("Running tool execute 5 bytes of code\n  execute completed (19 ms) · 2 child calls, 1 unsuccessful\n    done\n", w.buffered());
    try t.expectEqual(0, display.count);
}

test "failures without dispatch are bounded and expansion evicts old results" {
    var display: Display = .{};
    var buf: [4096]u8 = undefined;
    var w = Writer.fixed(&buf);
    for (0..5) |i| {
        const result: Result = .{
            .call_id = @fromBackingInt(i + 1),
            .name = "read",
            .status = .failed,
            .diagnostics = &.{.{ .severity = .@"error", .message = if (i == 0) "evicted" else "forbidden\x1b\n" }},
            .content = &.{.{ .text = .{ .text = &@as([8192]u8, @splat('a')) } }},
        };
        try published(&display, .{ .tool_result = result }, &w, false);
    }
    try t.expect(w.end < 200);
    try t.expect(std.mem.find(u8, w.buffered(), "forbidden") != null);
    w.end = 0;
    try display.details(&w);
    try t.expect(std.mem.find(u8, w.buffered(), "evicted") == null);
    try t.expect(std.mem.findScalar(u8, w.buffered(), 27) == null);
    try t.expectEqual(4, std.mem.count(u8, w.buffered(), "aaa...\n"));
}

test "a committed edit diff is terminal-only across all provider protocols" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const declared = try oct.Message.decode(t.allocator,
        \\{"role":"assistant","model":"demo/a","content":[{"type":"tool_call","id":"5","name":"edit","arguments":{"path":"file.txt","edits":[{"old":"requested","new":"replacement"}]}}],"stopReason":"tool_calls"}
    );
    defer declared.deinit();
    const reply = try oct.Message.decode(t.allocator,
        \\{"role":"tool_result","callId":"5","name":"edit","status":"completed","content":[{"type":"text","text":"Applied one edit."}],"details":{"diff":"- actual-old\n+ actual-new","other":"private-marker"},"diagnostics":[{"severity":"warn","message":"Check formatting."}]}
    );
    defer reply.deinit();
    var display: Display = .{};
    var buf: [1024]u8 = undefined;
    var w = Writer.fixed(&buf);
    try published(&display, declared.value, &w, false);
    try published(&display, reply.value, &w, true);
    try t.expectEqual(1, std.mem.count(u8, w.buffered(), "- actual-old + actual-new"));
    try t.expect(std.mem.find(u8, w.buffered(), "requested") == null);
    try t.expect(std.mem.find(u8, w.buffered(), "private-marker") == null);
    const request: oct.ModelRequest = .{
        .ticket = test_ticket,
        .model = declared.value.assistant.model,
        .instructions = "test",
        .cutoff = @fromBackingInt(6),
        .items = &.{ .{ .user = .{ .content = &.{.{ .text = .{ .text = "edit" } }} } }, declared.value, reply.value },
    };
    for (std.meta.tags(oct.Protocol)) |protocol| {
        const payload = try oct.encodeRequest(a, .{ .id = "a", .context_window = 32000 }, protocol, request, false);
        try t.expectEqual(1, std.mem.count(u8, payload, "Applied one edit."));
        try t.expectEqual(1, std.mem.count(u8, payload, "Check formatting."));
        for ([_]Text{ "actual-old", "actual-new", "private-marker" }) |marker|
            try t.expect(std.mem.find(u8, payload, marker) == null);
    }
}
