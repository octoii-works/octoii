//! Terminal-only projections of borrowed events. No raw JSON or provider data
//! is retained, even when details are enabled.
const std = @import("std");
const oct = @import("octoii_core");
const host = @import("octoii_host");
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

pub const Guidance = struct {
    id: oct.EntryId,
    turn: oct.EntryId,
    status: enum { accepted, injected, unprocessed } = .accepted,
    preview: Snippet(128) = .{},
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
    // Bounded to the kernel's simultaneous steering limit (128). Injected and
    // unprocessed entries leave pending immediately so later batches in the
    // same Turn never evict active items. Active-turn tracking, monotonic
    // watermarks and commit boundaries prevent duplicate receipts (including
    // from old turns or after restart) without guessing from committed.entries.
    pending: [128]Guidance = undefined,
    pending_count: usize = 0,
    recent_guidance: [16]Guidance = undefined,
    recent_guidance_count: usize = 0,
    recent_guidance_next: usize = 0,
    active_turn: ?oct.EntryId = null,
    highest_guidance_id: u64 = 0,
    highest_injected_id: u64 = 0,
    highest_turn_id: u64 = 0,
    saw_commit: bool = false,

    fn findPendingIndex(self: *const Display, id: oct.EntryId) ?usize {
        for (self.pending[0..self.pending_count], 0..) |item, i| if (item.id == id) return i;
        return null;
    }

    pub fn findGuidance(self: *Display, id: oct.EntryId) ?*Guidance {
        if (self.findPendingIndex(id)) |i| return &self.pending[i];
        for (self.recent_guidance[0..self.recent_guidance_count]) |*item| if (item.id == id) return item;
        return null;
    }

    fn recordFinalGuidance(self: *Display, item: Guidance) void {
        self.recent_guidance[self.recent_guidance_next] = item;
        self.recent_guidance_next = (self.recent_guidance_next + 1) % self.recent_guidance.len;
        self.recent_guidance_count = @min(self.recent_guidance_count + 1, self.recent_guidance.len);
    }

    fn acceptGuidance(self: *Display, receipt: oct.Receipt, w: *Writer) !void {
        const had_commit = self.saw_commit;
        self.saw_commit = false;
        const entry_num = @backingInt(receipt.entry);
        const turn_num = @backingInt(receipt.turn);
        if (receipt.entry == receipt.turn) {
            if (had_commit) {
                self.active_turn = receipt.turn;
                self.highest_turn_id = @max(self.highest_turn_id, turn_num);
            }
            return;
        }
        if (self.findPendingIndex(receipt.entry) != null) return;
        if (entry_num <= self.highest_guidance_id) return;
        if (self.highest_turn_id != 0 and turn_num < self.highest_turn_id) return;
        if (self.active_turn) |active| {
            if (receipt.turn != active) return;
        } else {
            if (!had_commit) return;
            self.active_turn = receipt.turn;
        }
        self.highest_guidance_id = entry_num;
        self.highest_turn_id = @max(self.highest_turn_id, turn_num);
        if (self.pending_count < self.pending.len) {
            self.pending[self.pending_count] = .{ .id = receipt.entry, .turn = receipt.turn, .status = .accepted };
            self.pending_count += 1;
        }
        try w.print("  guidance #{d} accepted\n", .{entry_num});
    }

    fn userText(content: []const oct.Content) Text {
        for (content) |part| switch (part) {
            .text => |value| if (value.text.len != 0) return value.text,
            .image => return "[image]",
        };
        return "";
    }

    fn isUnprocessedInBatch(entries: []const oct.Entry, id: oct.EntryId) bool {
        for (entries) |row| {
            if (row.data != .turn_end) continue;
            for (row.data.turn_end.unprocessed) |unprocessed_id| {
                if (unprocessed_id == id) return true;
            }
        }
        return false;
    }

    fn injectGuidance(self: *Display, entry: oct.Entry, w: *Writer) !void {
        const turn = entry.turn orelse return;
        if (entry.id == turn) return;
        const entry_num = @backingInt(entry.id);
        const turn_num = @backingInt(turn);
        const pending_idx = self.findPendingIndex(entry.id);
        if (pending_idx == null and entry_num <= self.highest_injected_id) return;
        if (pending_idx) |idx| {
            self.pending_count -= 1;
            self.pending[idx] = self.pending[self.pending_count];
        }
        self.highest_guidance_id = @max(self.highest_guidance_id, entry_num);
        self.highest_injected_id = @max(self.highest_injected_id, entry_num);
        self.highest_turn_id = @max(self.highest_turn_id, turn_num);
        const finalized: Guidance = .{ .id = entry.id, .turn = turn, .status = .injected, .preview = .init(userText(entry.data.message.user.content)) };
        self.recordFinalGuidance(finalized);
        if (finalized.preview.len != 0) {
            try w.print("  guidance #{d} applied: {s}\n", .{ entry_num, finalized.preview.text() });
        } else {
            try w.print("  guidance #{d} applied\n", .{entry_num});
        }
    }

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
        if (e != .input_accepted and e != .committed) self.saw_commit = false;
        switch (e) {
            .turn_start => |turn| {
                self.count = 0;
                self.active_turn = turn;
                self.highest_turn_id = @max(self.highest_turn_id, @backingInt(turn));
                var kept: usize = 0;
                for (self.pending[0..self.pending_count]) |item| {
                    if (item.turn != turn) continue;
                    self.pending[kept] = item;
                    kept += 1;
                }
                self.pending_count = kept;
            },
            .turn_end => |end| {
                self.count = 0;
                self.active_turn = null;
                self.highest_turn_id = @max(self.highest_turn_id, @backingInt(end.turn));
                for (end.unprocessed) |id| {
                    self.highest_guidance_id = @max(self.highest_guidance_id, @backingInt(id));
                    if (self.findPendingIndex(id)) |idx| {
                        var item = self.pending[idx];
                        self.pending_count -= 1;
                        self.pending[idx] = self.pending[self.pending_count];
                        item.status = .unprocessed;
                        self.recordFinalGuidance(item);
                    } else {
                        self.recordFinalGuidance(.{ .id = id, .turn = end.turn, .status = .unprocessed });
                    }
                }
                var kept: usize = 0;
                for (self.pending[0..self.pending_count]) |item| {
                    if (item.turn == end.turn) continue;
                    self.pending[kept] = item;
                    kept += 1;
                }
                self.pending_count = kept;
            },
            .input_accepted => |receipt| try self.acceptGuidance(receipt, w),
            // execute can start between message_end and committed. A read
            // may end before discovery publishes its result in a later batch.
            .message_end => |end| if (end.message == .assistant) self.remember(end.message.assistant.content),
            .committed => |batch| {
                self.saw_commit = true;
                for (batch.entries) |entry| {
                    if (entry.turn) |turn| {
                        self.highest_turn_id = @max(self.highest_turn_id, @backingInt(turn));
                        if (entry.data != .turn_end) self.active_turn = turn;
                    }
                    if (entry.data != .message) continue;
                    switch (entry.data.message) {
                        .user => |user| {
                            if (isUnprocessedInBatch(batch.entries, entry.id)) {
                                if (self.findPendingIndex(entry.id)) |idx| {
                                    self.pending[idx].preview = .init(userText(user.content));
                                }
                            } else {
                                try self.injectGuidance(entry, w);
                            }
                        },
                        .assistant => |msg| self.remember(msg.content),
                        .tool_result => |result| try self.finish(result, now, w, expanded),
                        else => {},
                    }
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

test "guidance acceptance, duplicate submission and injection update one display entry by EntryId" {
    for ([_]bool{ false, true }) |durable| {
        if (durable and @import("builtin").os.tag == .wasi) continue;
        var tmp = t.tmpDir(.{});
        defer tmp.cleanup();
        var arena = std.heap.ArenaAllocator.init(t.allocator);
        defer arena.deinit();
        const a = arena.allocator();
        const thread_id = oct.ThreadId.init(0x019b8a120000, if (durable) 9 else 8);
        var disk = if (durable) try host.DiskStore.create(t.io, tmp.dir, thread_id) else undefined;
        defer if (durable) disk.deinit();
        var th = try oct.Thread.init(t.allocator, .{
            .id = thread_id,
            .model = .{ .provider = "demo", .id = "test" },
            .durable = durable,
        });
        defer th.deinit();

        const flush = struct {
            fn commit(is_durable: bool, d: *host.DiskStore, alloc: std.mem.Allocator, thread: *oct.Thread, out: []const oct.Output) ![]const oct.Output {
                if (!is_durable) return out;
                try t.expectEqual(1, out.len);
                return thread.step(.{ .committed = try d.commit(alloc, out[0].effect.commit) });
            }
        }.commit;

        var display: Display = .{ .thread = thread_id };
        var buf: [1024]u8 = undefined;
        var w = Writer.fixed(&buf);

        const start = try flush(durable, &disk, a, &th, try th.step(.{ .prompt = .{
            .request_id = "task-1",
            .timestamp = 1,
            .content = &.{.{ .text = .{ .text = "initial task" } }},
        } }));
        for (start) |row| if (row == .event) try display.event(row.event, 1, &w, false);
        try t.expectEqual(0, display.pending_count);
        try t.expectEqual(0, display.recent_guidance_count);
        try t.expectEqual(0, w.end);
        const turn = start[2].event.turn_start;
        const first_ticket = start[4].effect.model.ticket;
        const offset_before = th.store.position.offset;

        // Output 1: initial guidance acceptance (empty committed entries + input_accepted).
        const steer: oct.Input = .{ .prompt = .{
            .request_id = "steer-1",
            .timestamp = 2,
            .content = &.{.{ .text = .{ .text = "focus on edge cases" } }},
        } };
        const accepted = try flush(durable, &disk, a, &th, try th.step(steer));
        try t.expectEqual(2, accepted.len);
        try t.expectEqual(0, accepted[0].event.committed.entries.len);
        try t.expectEqual(offset_before, th.store.position.offset);
        const receipt = accepted[1].event.input_accepted;
        try t.expectEqual(turn, receipt.turn);
        try t.expect(receipt.entry != turn);
        for (accepted) |row| {
            try t.expect(row == .event);
            try display.event(row.event, 2, &w, false);
        }
        try t.expectEqual(1, display.pending_count);
        try t.expectEqual(0, display.recent_guidance_count);
        try t.expectEqual(receipt.entry, display.pending[0].id);
        try t.expectEqual(turn, display.pending[0].turn);
        try t.expectEqual(.accepted, display.pending[0].status);
        const after_accept = try std.fmt.allocPrint(a, "  guidance #{d} accepted\n", .{@backingInt(receipt.entry)});
        try t.expectEqualStrings(after_accept, w.buffered());

        // Output 2: duplicate submission with the same RequestId and content produces
        // the exact same input_accepted without a new committed event or display duplicate.
        const pos_before_dup = th.store.position;
        const duplicate = try th.step(steer);
        try t.expectEqual(1, duplicate.len);
        try t.expectEqual(receipt, duplicate[0].event.input_accepted);
        try t.expectEqual(pos_before_dup, th.store.position);
        const len_before_dup = w.end;
        try display.event(duplicate[0].event, 3, &w, false);
        try t.expectEqual(1, display.pending_count);
        try t.expectEqual(receipt.entry, display.pending[0].id);
        try t.expectEqual(.accepted, display.pending[0].status);
        try t.expectEqual(len_before_dup, w.end);

        // Output 3: guidance injection into History updates the existing EntryId in place
        // and frees its slot in pending.
        const injected = try flush(durable, &disk, a, &th, try th.step(.{ .model_event = .{
            .ticket = first_ticket,
            .timestamp = 4,
            .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "draft" } }}, .usage = .{ .input = 2, .output = 1 } } },
        } }));
        var saw_accepted = false;
        var saw_injected = false;
        for (injected) |row| if (row == .event) {
            if (row.event == .input_accepted) saw_accepted = true;
            if (row.event == .committed) {
                for (row.event.committed.entries) |entry| {
                    if (entry.id == receipt.entry and entry.data == .message and entry.data.message == .user) saw_injected = true;
                }
            }
            try display.event(row.event, 4, &w, false);
        };
        try t.expect(!saw_accepted and saw_injected);
        try t.expectEqual(0, display.pending_count);
        try t.expectEqual(1, display.recent_guidance_count);
        const record = display.findGuidance(receipt.entry).?;
        try t.expectEqual(receipt.entry, record.id);
        try t.expectEqual(.injected, record.status);
        try t.expectEqualStrings("focus on edge cases", record.preview.text());
        const expected_text = try std.fmt.allocPrint(a, "  guidance #{d} accepted\n  guidance #{d} applied: focus on edge cases\n", .{
            @backingInt(receipt.entry),
            @backingInt(receipt.entry),
        });
        try t.expectEqualStrings(expected_text, w.buffered());

        // Verify borrowed model items and copy the next ticket before stepping again.
        const next_model = injected[injected.len - 1].effect.model;
        try t.expectEqual(3, next_model.items.len);
        try t.expectEqualStrings("focus on edge cases", next_model.items[2].user.content[0].text.text);
        const next_ticket = next_model.ticket;

        // A duplicate submission after injection still returns the original receipt
        // without committed or reverting display state.
        const post_dup = try th.step(steer);
        try t.expectEqual(1, post_dup.len);
        try t.expectEqual(receipt, post_dup[0].event.input_accepted);
        try display.event(post_dup[0].event, 5, &w, false);
        try t.expectEqual(0, display.pending_count);
        try t.expectEqual(.injected, display.findGuidance(receipt.entry).?.status);
        try t.expectEqualStrings(expected_text, w.buffered());

        const done = try flush(durable, &disk, a, &th, try th.step(.{ .model_event = .{
            .ticket = next_ticket,
            .timestamp = 6,
            .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "final" } }}, .usage = .{ .input = 3, .output = 1 } } },
        } }));
        for (done) |row| if (row == .event) try display.event(row.event, 6, &w, false);
        try t.expectEqual(.idle, th.status());

        // A duplicate submission from an earlier Turn never re-displays, even on
        // a freshly created Display instance after restart.
        const old_dup = try th.step(steer);
        try t.expectEqual(1, old_dup.len);
        try t.expectEqual(receipt, old_dup[0].event.input_accepted);
        try display.event(old_dup[0].event, 7, &w, false);
        try t.expectEqualStrings(expected_text, w.buffered());

        var restarted: Display = .{ .thread = thread_id };
        var rbuf: [128]u8 = undefined;
        var rw = Writer.fixed(&rbuf);
        try restarted.event(old_dup[0].event, 8, &rw, false);
        try t.expectEqual(0, rw.end);
        try t.expectEqual(0, restarted.pending_count);
    }
}

test "same turn exceeding 128 cumulative guidance entries across batches stays bounded without duplicates or missed updates" {
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const thread_id = oct.ThreadId.init(0x019b8a120000, 10);
    var th = try oct.Thread.init(t.allocator, .{
        .id = thread_id,
        .model = .{ .provider = "demo", .id = "test" },
        .durable = false,
    });
    defer th.deinit();

    var display: Display = .{ .thread = thread_id };
    var buf: [256]u8 = undefined;
    var w = Writer.fixed(&buf);

    const start = try th.step(.{ .prompt = .{
        .request_id = "long-turn",
        .timestamp = 1,
        .content = &.{.{ .text = .{ .text = "start" } }},
    } });
    for (start) |row| if (row == .event) try display.event(row.event, 1, &w, false);
    var ticket = start[4].effect.model.ticket;

    var first_receipt: oct.Receipt = undefined;
    var late_receipt: oct.Receipt = undefined;
    var ts: u64 = 2;

    // Two batches of 80 guidance entries in the SAME Turn (160 total > 128).
    for (0..2) |batch_idx| {
        var batch_receipts: [80]oct.Receipt = undefined;
        for (0..80) |j| {
            const seq = batch_idx * 80 + j;
            const key = try std.fmt.allocPrint(a, "g-{d}", .{seq});
            const body = try std.fmt.allocPrint(a, "item-{d}", .{seq});
            const input: oct.Input = .{ .prompt = .{
                .request_id = key,
                .timestamp = ts,
                .content = &.{.{ .text = .{ .text = body } }},
            } };
            ts += 1;
            const out = try th.step(input);
            try t.expectEqual(2, out.len);
            const receipt = out[1].event.input_accepted;
            batch_receipts[j] = receipt;
            if (seq == 0) first_receipt = receipt;
            if (seq == 159) late_receipt = receipt;

            w.end = 0;
            for (out) |row| try display.event(row.event, ts, &w, false);
            const expected_accept = try std.fmt.allocPrint(a, "  guidance #{d} accepted\n", .{@backingInt(receipt.entry)});
            try t.expectEqualStrings(expected_accept, w.buffered());
            try t.expectEqual(j + 1, display.pending_count);

            // Immediate duplicate of current item (including items #129..#160) produces no output.
            w.end = 0;
            const dup = try th.step(input);
            try t.expectEqual(1, dup.len);
            try t.expectEqual(receipt, dup[0].event.input_accepted);
            try display.event(dup[0].event, ts, &w, false);
            try t.expectEqual(0, w.end);
            try t.expectEqual(j + 1, display.pending_count);
        }

        // Duplicate of item #0 from the first batch while batch 2 is pending must not re-display.
        if (batch_idx == 1) {
            w.end = 0;
            const old = try th.step(.{ .prompt = .{
                .request_id = "g-0",
                .timestamp = ts,
                .content = &.{.{ .text = .{ .text = "item-0" } }},
            } });
            try t.expectEqual(1, old.len);
            try t.expectEqual(first_receipt, old[0].event.input_accepted);
            try display.event(old[0].event, ts, &w, false);
            try t.expectEqual(0, w.end);
            try t.expectEqual(80, display.pending_count);
        }

        // Complete the step so all 80 queued items inject together and free pending slots.
        const injected = try th.step(.{ .model_event = .{
            .ticket = ticket,
            .timestamp = ts,
            .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "step" } }}, .usage = .{ .input = 1, .output = 1 } } },
        } });
        ts += 1;
        var applied_buf = std.Io.Writer.Allocating.init(a);
        defer applied_buf.deinit();
        for (injected) |row| if (row == .event) try display.event(row.event, ts, &applied_buf.writer, false);
        try t.expectEqual(0, display.pending_count);
        for (batch_receipts, 0..) |r, j| {
            const seq = batch_idx * 80 + j;
            const expected_line = try std.fmt.allocPrint(a, "  guidance #{d} applied: item-{d}\n", .{ @backingInt(r.entry), seq });
            try t.expectEqual(1, std.mem.count(u8, applied_buf.written(), expected_line));
        }
        ticket = injected[injected.len - 1].effect.model.ticket;
    }

    // Finish Turn 1 and start Turn 2; duplicates of #0 and #159 must never re-display.
    const done = try th.step(.{ .model_event = .{
        .ticket = ticket,
        .timestamp = ts,
        .data = .{ .finished = .{ .content = &.{.{ .text = .{ .text = "done" } }}, .usage = .{ .input = 1, .output = 1 } } },
    } });
    for (done) |row| if (row == .event) try display.event(row.event, ts, &w, false);
    const next_turn = try th.step(.{ .prompt = .{
        .request_id = "turn-2",
        .timestamp = ts + 1,
        .content = &.{.{ .text = .{ .text = "second turn" } }},
    } });
    for (next_turn) |row| if (row == .event) try display.event(row.event, ts + 1, &w, false);
    for ([_]struct { key: Text, body: Text, expected: oct.Receipt }{
        .{ .key = "g-0", .body = "item-0", .expected = first_receipt },
        .{ .key = "g-159", .body = "item-159", .expected = late_receipt },
    }) |case| {
        w.end = 0;
        const dup = try th.step(.{ .prompt = .{
            .request_id = case.key,
            .timestamp = ts + 2,
            .content = &.{.{ .text = .{ .text = case.body } }},
        } });
        try t.expectEqual(1, dup.len);
        try t.expectEqual(case.expected, dup[0].event.input_accepted);
        try display.event(dup[0].event, ts + 2, &w, false);
        try t.expectEqual(0, w.end);
    }
}

test "steering accepted during committed parallel reads displays and deduplicates" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    var tmp = t.tmpDir(.{});
    defer tmp.cleanup();
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var fs: oct.MemoryFS = .{ .gpa = t.allocator };
    defer fs.deinit();
    const env: oct.ExecutionEnv = .{ .fs = fs.interface("mem"), .cwd = "/project" };
    try env.fs.write.?(env.fs.context, t.io, "/project/a.txt", "alpha");
    try env.fs.write.?(env.fs.context, t.io, "/project/b.txt", "beta");
    const thread_id = oct.ThreadId.init(0x019b8a120000, 11);
    var disk = try host.DiskStore.create(t.io, tmp.dir, thread_id);
    defer disk.deinit();
    var th = try oct.Thread.init(t.allocator, .{
        .id = thread_id,
        .model = .{ .provider = "demo", .id = "test" },
        .durable = true,
        .env = env,
    });
    defer th.deinit();

    var display: Display = .{ .thread = thread_id };
    var buf: [2048]u8 = undefined;
    var w = Writer.fixed(&buf);

    const discover_out = try th.step(.{ .prompt = .{
        .request_id = "prov-task",
        .timestamp = 1,
        .content = &.{.{ .text = .{ .text = "read both" } }},
    } });
    const init_q = discover_out[0].effect.discover;
    const commit1 = try th.step(.{ .discovered = try oct.discover(env, t.io, a, init_q, 2) });
    const started = try th.step(.{ .committed = try disk.commit(a, commit1[0].effect.commit) });
    for (started) |row| if (row == .event) try display.event(row.event, 2, &w, false);
    const turn = started[2].event.turn_start;
    const first_ticket = started[4].effect.model.ticket;

    // Two parallel safe reads publish the assistant message before dispatch.
    const args_a = try std.json.parseFromSliceLeaky(std.json.Value, a, "{\"path\":\"a.txt\"}", .{});
    const args_b = try std.json.parseFromSliceLeaky(std.json.Value, a, "{\"path\":\"b.txt\"}", .{});
    const reads_commit = try th.step(.{ .model_event = .{
        .ticket = first_ticket,
        .timestamp = 3,
        .data = .{ .finished = .{ .content = &.{
            .{ .tool_call = .{ .id = @fromBackingInt(10), .name = "read", .arguments = args_a } },
            .{ .tool_call = .{ .id = @fromBackingInt(11), .name = "read", .arguments = args_b } },
        } } },
    } });
    const reads_out = try th.step(.{ .committed = try disk.commit(a, reads_commit[0].effect.commit) });
    var call_a: oct.Invocation = undefined;
    var call_b: oct.Invocation = undefined;
    var call_count: usize = 0;
    for (reads_out) |row| switch (row) {
        .event => |ev| try display.event(ev, 3, &w, false),
        .effect => |ef| {
            const c = ef.tool;
            if (call_count == 0) call_a = .{ .ticket = c.ticket, .name = try a.dupe(u8, c.name), .arguments = args_a } else call_b = .{ .ticket = c.ticket, .name = try a.dupe(u8, c.name), .arguments = args_b };
            call_count += 1;
        },
    };
    try t.expectEqual(2, call_count);

    // Steering during parallel reads updates execution state with an empty entries commit.
    const steer: oct.Input = .{ .prompt = .{
        .request_id = "prov-steer",
        .timestamp = 4,
        .content = &.{.{ .text = .{ .text = "checkpoint guidance" } }},
    } };
    const steer_commit = try th.step(steer);
    const steer_out = try th.step(.{ .committed = try disk.commit(a, steer_commit[0].effect.commit) });
    try t.expectEqual(2, steer_out.len);
    try t.expectEqual(0, steer_out[0].event.committed.entries.len);
    const receipt = steer_out[1].event.input_accepted;
    try t.expectEqual(turn, receipt.turn);
    try t.expect(receipt.entry != turn);

    w.end = 0;
    for (steer_out) |row| try display.event(row.event, 4, &w, false);
    const expected_accept = try std.fmt.allocPrint(a, "  guidance #{d} accepted\n", .{@backingInt(receipt.entry)});
    try t.expectEqualStrings(expected_accept, w.buffered());
    try t.expectEqual(1, display.pending_count);

    // Duplicate submission must produce no new display output.
    w.end = 0;
    const dup = try th.step(steer);
    try t.expectEqual(1, dup.len);
    try t.expectEqual(receipt, dup[0].event.input_accepted);
    try display.event(dup[0].event, 5, &w, false);
    try t.expectEqual(0, w.end);

    // Complete both reads without holding borrowed outputs across steps, and
    // verify the original EntryId updates on injection.
    const drive = struct {
        fn settle(d: *host.DiskStore, e: oct.ExecutionEnv, alloc: std.mem.Allocator, thread: *oct.Thread, initial: []const oct.Output, disp: *Display, writer: *Writer, ts: u64) !void {
            var cur = initial;
            for (0..8) |_| {
                var next: ?oct.Input = null;
                for (cur) |row| switch (row) {
                    .event => |ev| try disp.event(ev, ts, writer, false),
                    .effect => |ef| switch (ef) {
                        .commit => |c| next = .{ .committed = try d.commit(alloc, c) },
                        .discover => |q| next = .{ .discovered = try oct.discover(e, t.io, alloc, q, ts) },
                        .model => {},
                        else => return error.UnexpectedEffect,
                    },
                };
                if (next) |in| cur = try thread.step(in) else return;
            }
            return error.TooManySteps;
        }
    }.settle;
    const res_a = try oct.executeTool(env, t.io, a, call_a, 6);
    const res_b = try oct.executeTool(env, t.io, a, call_b, 6);
    w.end = 0;
    try drive(&disk, env, a, &th, try th.step(.{ .tool_result = res_a }), &display, &w, 7);
    try drive(&disk, env, a, &th, try th.step(.{ .tool_result = res_b }), &display, &w, 8);
    try t.expectEqual(0, display.pending_count);
    const expected_apply = try std.fmt.allocPrint(a, "  guidance #{d} applied: checkpoint guidance\n", .{@backingInt(receipt.entry)});
    try t.expectEqual(1, std.mem.count(u8, w.buffered(), expected_apply));
}

test "cancelled and failed turns archiving unprocessed guidance never display applied" {
    var th = try oct.Thread.init(t.allocator, .{
        .id = oct.ThreadId.init(0x019b8a120000, 12),
        .model = .{ .provider = "demo", .id = "test" },
    });
    defer th.deinit();

    var display: Display = .{ .thread = th.id };
    var buf: [2048]u8 = undefined;
    var w = Writer.fixed(&buf);

    // 1. Real Thread cancellation: pending steering is archived in the same
    //    committed batch as turn_end.unprocessed and must never print "applied".
    const started = try th.step(.{ .prompt = .{
        .request_id = "cancel-task",
        .timestamp = 1,
        .content = &.{.{ .text = .{ .text = "start" } }},
    } });
    for (started) |row| if (row == .event) try display.event(row.event, 1, &w, false);
    const turn = started[2].event.turn_start;

    w.end = 0;
    const steered = try th.step(.{ .prompt = .{
        .request_id = "cancel-steer",
        .timestamp = 2,
        .content = &.{.{ .text = .{ .text = "keep this" } }},
    } });
    for (steered) |row| if (row == .event) try display.event(row.event, 2, &w, false);
    const guidance_id = steered[1].event.input_accepted.entry;
    try t.expectEqual(1, display.pending_count);

    w.end = 0;
    const cancelled = try th.step(.{ .cancel = .{ .turn = turn, .timestamp = 3 } });
    for (cancelled) |row| if (row == .event) try display.event(row.event, 3, &w, false);
    try t.expectEqual(0, w.end);
    try t.expect(std.mem.find(u8, w.buffered(), "applied") == null);
    try t.expectEqual(0, display.pending_count);
    try t.expectEqual(0, display.highest_injected_id);
    const recorded = display.findGuidance(guidance_id) orelse return error.MissingGuidance;
    try t.expectEqual(.unprocessed, recorded.status);
    try t.expectEqualStrings("keep this", recorded.preview.text());

    // 2. Failed turn (including fresh Display after restart without prior pending):
    //    archived unprocessed steering in committed + turn_end must not print "applied".
    var fresh: Display = .{ .thread = th.id };
    w.end = 0;
    const fail_turn: oct.EntryId = @fromBackingInt(20);
    const fail_guidance: oct.EntryId = @fromBackingInt(21);
    const fail_end: oct.EntryId = @fromBackingInt(22);
    const archived_user: oct.Entry = .{
        .id = fail_guidance,
        .turn = fail_turn,
        .timestamp = 4,
        .data = .{ .message = .{ .user = .{ .content = &.{.{ .text = .{ .text = "failed turn note" } }} } } },
    };
    const archived_end: oct.Entry = .{
        .id = fail_end,
        .turn = fail_turn,
        .timestamp = 4,
        .data = .{ .turn_end = .{ .turn = fail_turn, .status = .failed, .unprocessed = &.{fail_guidance} } },
    };
    try fresh.event(.{ .committed = .{ .entries = &.{ archived_user, archived_end }, .position = .{} } }, 4, &w, false);
    try fresh.event(.{ .turn_end = .{ .turn = fail_turn, .status = .failed, .unprocessed = &.{fail_guidance} } }, 4, &w, false);
    try t.expectEqual(0, w.end);
    try t.expectEqual(0, fresh.highest_injected_id);
    const failed_recorded = fresh.findGuidance(fail_guidance) orelse return error.MissingGuidance;
    try t.expectEqual(.unprocessed, failed_recorded.status);
}
