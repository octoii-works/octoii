//! Native line editing and input during model I/O. Only the foreground
//! driver owns the editor, Thread and Journal.
const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;
const core = @import("octoii");
const Session = @import("sessions.zig").Session;
const http = @import("http.zig");
const stdin = Io.File.stdin;
const stdout = Io.File.stdout;
const native = @import("builtin").os.tag == .macos or @import("builtin").os.tag == .linux;
const limit = 1024 * 1024;
const commands = [_][]const u8{ "/new", "/resume", "/fork", "/model", "/compact", "/context", "/unprocessed", "/login", "/reload", "/help", "/exit" };
const Raw = struct {
    saved: if (native) std.posix.termios else void,
    fn start(io: Io) !Raw {
        if (!native) return error.UnsupportedPlatform;
        const fd = stdin().handle;
        const old = try std.posix.tcgetattr(fd);
        var mode = old;
        mode.lflag.ECHO = false;
        mode.lflag.ICANON = false;
        mode.lflag.ISIG = false;
        mode.lflag.IEXTEN = false;
        mode.iflag.IXON = false;
        mode.cc[@backingInt(std.posix.V.MIN)] = 1;
        mode.cc[@backingInt(std.posix.V.TIME)] = 0;
        try std.posix.tcsetattr(fd, .NOW, mode);
        errdefer std.posix.tcsetattr(fd, .NOW, old) catch {};
        try stdout().writeStreamingAll(io, "\x1b[?2004h");
        return .{ .saved = old };
    }
    fn stop(raw: Raw, io: Io) void {
        if (!native) return;
        std.posix.tcsetattr(stdin().handle, .NOW, raw.saved) catch {};
        stdout().writeStreamingAll(io, "\x1b[?2004l") catch {};
    }
};
fn ready(reader: *Io.Reader, ms: i32) !bool {
    if (reader.bufferedLen() != 0) return true;
    var fds = [_]std.posix.pollfd{.{ .fd = stdin().handle, .events = std.posix.POLL.IN, .revents = 0 }};
    return try std.posix.poll(&fds, ms) != 0;
}
fn columns() usize {
    var size: std.posix.winsize = undefined;
    if (std.c.ioctl(stdout().handle, std.posix.T.IOCGWINSZ, &size) != 0 or size.col == 0) return 80;
    return @max(size.col, 4);
}
fn previous(text: []const u8, i: usize) usize {
    var j = i -| 1;
    while (j > 0 and text[j] & 0xc0 == 0x80) j -= 1;
    return j;
}
fn next(text: []const u8, i: usize) usize {
    if (i >= text.len) return text.len;
    var j = i + 1;
    while (j < text.len and text[j] & 0xc0 == 0x80) j += 1;
    return j;
}
fn width(bytes: []const u8) usize {
    const cp = std.unicode.utf8Decode(bytes) catch return 1;
    return switch (cp) {
        0x300...0x36f, 0x200d, 0xfe00...0xfe0f => 0,
        0x1100...0x115f, 0x2329...0x232a, 0x2e80...0xa4cf, 0xac00...0xd7a3, 0xf900...0xfaff, 0xfe10...0xfe19, 0xfe30...0xfe6f, 0xff01...0xff60, 0xffe0...0xffe6, 0x1f300...0x1faff, 0x20000...0x3fffd => 2,
        else => 1,
    };
}
const Action = enum { edit, submit, cancel, exit, toggle };
pub const Line = struct { text: []const u8, pasted: bool = false };
pub const Editor = struct {
    gpa: Allocator,
    io: Io,
    reader: *Io.Reader,
    verbose: bool,
    exit_after_turn: bool = false,
    model_change: ?struct {
        context: *anyopaque,
        select: *const fn (*anyopaque, *Session, []const u8) anyerror!bool,
    } = null,
    text: std.ArrayList(u8) = .empty,
    cursor: usize = 0,
    pasted: bool = false,
    history: std.ArrayList(Line) = .empty,
    position: usize = 0,
    draft: ?Line = null,
    last_detail: []const u8 = "",
    parent: ?core.thread.OperationId = null,
    children: usize = 0,
    failures: usize = 0,
    elapsed: i64 = 0,

    pub fn deinit(self: *Editor) void {
        self.text.deinit(self.gpa);
        for (self.history.items) |line| self.gpa.free(line.text);
        self.history.deinit(self.gpa);
        if (self.draft) |d| self.gpa.free(d.text);
        self.gpa.free(self.last_detail);
    }
    fn reset(self: *Editor) void {
        self.text.clearRetainingCapacity();
        self.cursor = 0;
        self.position = self.history.items.len;
        self.pasted = false;
        if (self.draft) |d| self.gpa.free(d.text);
        self.draft = null;
    }
    fn insert(self: *Editor, bytes: []const u8) !void {
        if (bytes.len > limit - self.text.items.len) return error.InputTooLong;
        try self.text.insertSlice(self.gpa, self.cursor, bytes);
        self.cursor += bytes.len;
    }
    fn remove(self: *Editor, from: usize, to: usize) void {
        self.text.replaceRangeAssumeCapacity(from, to - from, "");
        self.cursor = from;
    }
    fn browse(self: *Editor, up: bool) !void {
        if (up and self.position == 0 or !up and self.position == self.history.items.len) return;
        if (self.draft == null) self.draft = .{ .text = try self.gpa.dupe(u8, self.text.items), .pasted = self.pasted };
        if (up) self.position -= 1 else self.position += 1;
        const line = if (self.position == self.history.items.len) self.draft.? else self.history.items[self.position];
        self.text.clearRetainingCapacity();
        self.cursor = 0;
        try self.insert(line.text);
        self.pasted = line.pasted;
    }
    fn take(self: *Editor) !Line {
        if (!std.unicode.utf8ValidateSlice(self.text.items)) return error.InvalidInput;
        const line: Line = .{ .text = try self.gpa.dupe(u8, self.text.items), .pasted = self.pasted };
        errdefer self.gpa.free(line.text);
        try self.history.append(self.gpa, line);
        if (self.history.items.len > 64) self.gpa.free(self.history.orderedRemove(0).text);
        self.reset();
        return line;
    }
    fn complete(self: *Editor) !void {
        if (self.cursor != self.text.items.len or self.pasted or self.cursor == 0) return;
        var common: ?[]const u8 = null;
        for (commands) |cmd| {
            if (!std.mem.startsWith(u8, cmd, self.text.items)) continue;
            if (common) |c| {
                var i: usize = 0;
                while (i < c.len and i < cmd.len and c[i] == cmd[i]) i += 1;
                common = c[0..i];
            } else common = cmd;
        }
        if (common) |c| try self.insert(c[self.cursor..]);
    }
    fn escape(self: *Editor) !Action {
        if (!try ready(self.reader, 40)) return .cancel;
        const first = try self.reader.peekByte();
        if (first != '[' and first != 'O') return .cancel;
        self.reader.toss(1);
        var seq: [24]u8 = undefined;
        var len: usize = 0;
        while (len < seq.len) {
            if (!try ready(self.reader, 60)) return .edit;
            const c = try self.reader.takeByte();
            seq[len] = c;
            len += 1;
            if (c >= 0x40 and c <= 0x7e) break;
        }
        const s = seq[0..len];
        const eql = std.mem.eql;
        if (eql(u8, s, "A")) {
            try self.browse(true);
        } else if (eql(u8, s, "B")) {
            try self.browse(false);
        } else if (eql(u8, s, "C")) {
            self.cursor = next(self.text.items, self.cursor);
        } else if (eql(u8, s, "D")) {
            self.cursor = previous(self.text.items, self.cursor);
        } else if (eql(u8, s, "H") or eql(u8, s, "1~")) {
            self.cursor = 0;
        } else if (eql(u8, s, "F") or eql(u8, s, "4~")) {
            self.cursor = self.text.items.len;
        } else if (eql(u8, s, "3~")) {
            self.remove(self.cursor, next(self.text.items, self.cursor));
        } else if (eql(u8, s, "13;2u") or eql(u8, s, "27;2;13~")) {
            try self.insert("\n");
        } else if (eql(u8, s, "200~")) {
            self.pasted = true;
            const end = "\x1b[201~";
            var paste: std.ArrayList(u8) = .empty;
            defer paste.deinit(self.gpa);
            while (!std.mem.endsWith(u8, paste.items, end)) {
                if (paste.items.len >= limit + end.len) return error.InputTooLong;
                try paste.append(self.gpa, try self.reader.takeByte());
            }
            const body = paste.items[0 .. paste.items.len - end.len];
            if (!std.unicode.utf8ValidateSlice(body)) return error.InvalidInput;
            try self.insert(body);
        }
        return .edit;
    }
    fn key(self: *Editor) !Action {
        const c = self.reader.takeByte() catch |err| switch (err) {
            error.EndOfStream => return .exit,
            else => return err,
        };
        switch (c) {
            1 => self.cursor = 0,
            5 => self.cursor = self.text.items.len,
            3 => if (self.text.items.len == 0) return .cancel else self.reset(),
            4 => if (self.text.items.len == 0) return .exit else self.remove(self.cursor, next(self.text.items, self.cursor)),
            8, 127 => self.remove(previous(self.text.items, self.cursor), self.cursor),
            9 => try self.complete(),
            10, 13 => return .submit,
            15 => return .toggle,
            21 => self.reset(),
            27 => return self.escape(),
            32...126, 128...255 => {
                var bytes: [4]u8 = undefined;
                const n = std.unicode.utf8ByteSequenceLength(c) catch return .edit;
                bytes[0] = c;
                for (bytes[1..n]) |*b| {
                    if (!try ready(self.reader, 100)) return .edit;
                    b.* = try self.reader.takeByte();
                }
                if (std.unicode.utf8ValidateSlice(bytes[0..n])) try self.insert(bytes[0..n]);
            },
            else => {},
        }
        return .edit;
    }
    fn draw(self: *Editor, prefix: []const u8) !void {
        try self.redraw(prefix, true);
    }
    fn redraw(self: *Editor, prefix: []const u8, show_label: bool) !void {
        const text = self.text.items;
        const cols = columns();
        const label = if (prefix.len + 4 < cols) prefix else "> ";
        const available = cols - label.len - 1;
        var start = self.cursor;
        var used: usize = 0;
        while (start != 0) {
            const j = previous(text, start);
            const cells = width(text[j..start]);
            if (cells + used > available) break;
            used += cells;
            start = j;
        }
        var buf: std.ArrayList(u8) = .empty;
        defer buf.deinit(self.gpa);
        if (show_label) {
            try buf.appendSlice(self.gpa, "\r\x1b[2K");
            try buf.appendSlice(self.gpa, label);
        } else try buf.print(self.gpa, "\r\x1b[{d}C\x1b[K", .{label.len});
        var back: usize = 0;
        var i = start;
        while (i < text.len) {
            const j = next(text, i);
            const unit = text[i..j];
            const cells = width(unit);
            if (i >= self.cursor) {
                if (used + back + cells > available) break;
                back += cells;
            }
            const cp = try std.unicode.utf8Decode(unit);
            const shown: []const u8 = switch (cp) {
                10, 13 => "↵",
                0...9, 11, 12, 14...31, 127...159, 0x202a...0x202e, 0x2066...0x2069 => "?",
                else => unit,
            };
            try buf.appendSlice(self.gpa, shown);
            i = j;
        }
        if (back != 0) try buf.print(self.gpa, "\x1b[{d}D", .{back});
        try stdout().writeStreamingAll(self.io, buf.items);
    }
    fn toggle(self: *Editor) !void {
        self.verbose = !self.verbose;
        try stdout().writeStreamingAll(self.io, if (self.verbose) "\r\x1b[2KDetails on\n" else "\r\x1b[2KDetails off\n");
        if (self.verbose and self.last_detail.len > 0) try stdout().writeStreamingAll(self.io, self.last_detail);
    }
    pub fn flushTools(self: *Editor) !void {
        if (self.parent == null) return;
        var buf: [160]u8 = undefined;
        const summary = try std.fmt.bufPrint(&buf, "execute · {d} calls · {d} failed ({d} ms)\n", .{ self.children, self.failures, self.elapsed });
        try Io.File.stderr().writeStreamingAll(self.io, summary);
        self.parent = null;
        self.children = 0;
        self.failures = 0;
        self.elapsed = 0;
    }

    pub fn report(self: *Editor, call: core.thread.Invocation, result: core.thread.Result, elapsed: i64, summary: []const u8, detail: []const u8) !void {
        if (self.parent != call.parent) try self.flushTools();
        const copy = try self.gpa.dupe(u8, detail);
        self.gpa.free(self.last_detail);
        self.last_detail = copy;
        if (call.parent != null) {
            self.parent = call.parent;
            self.children += 1;
            self.failures += @intFromBool(result.outcome != .ok);
            self.elapsed += elapsed;
            if (!self.verbose and result.outcome == .ok and call.action != .edit) return;
        }
        try Io.File.stderr().writeStreamingAll(self.io, if (self.verbose) detail else summary);
    }

    pub fn readLine(self: *Editor, prefix: []const u8) !?Line {
        const raw = try Raw.start(self.io);
        defer raw.stop(self.io);
        try self.draw(prefix);
        var cols = columns();
        while (true) {
            if (!try ready(self.reader, 150)) {
                const resized = columns();
                if (resized != cols) {
                    cols = resized;
                    try self.draw(prefix);
                }
                continue;
            }
            switch (try self.key()) {
                .submit => {
                    try self.redraw(prefix, false);
                    try stdout().writeStreamingAll(self.io, "\n");
                    return try self.take();
                },
                .exit => {
                    try stdout().writeStreamingAll(self.io, "\n");
                    return null;
                },
                .cancel => self.reset(),
                .toggle => {
                    try self.toggle();
                    try self.draw(prefix);
                    continue;
                },
                .edit => {},
            }
            if (self.reader.bufferedLen() == 0) try self.redraw(prefix, false);
        }
    }
};

// Only this task uses the HTTP client and its response arena. The UI copies
// provisional text under a lock. No worker has access to a Thread.
const Transport = struct {
    client: *std.http.Client,
    arena: Allocator,
    request: @import("transport.zig").Prepared,
    finished: Io.Event = .unset,
    report: *http.Report,
    mutex: Io.Mutex = .init,
    preview: [256]u8 = undefined,
    len: usize = 0,
    changed: bool = false,

    fn delta(ptr: *anyopaque, bytes: []const u8) !void {
        const self: *Transport = @ptrCast(@alignCast(ptr));
        self.mutex.lockUncancelable(self.client.io);
        defer self.mutex.unlock(self.client.io);
        const incoming = bytes[bytes.len -| self.preview.len..];
        const keep = @min(self.len, self.preview.len - incoming.len);
        std.mem.copyForwards(u8, self.preview[0..keep], self.preview[self.len - keep .. self.len]);
        @memcpy(self.preview[keep..][0..incoming.len], incoming);
        self.len = keep + incoming.len;
        self.changed = true;
    }
    fn run(self: *Transport, summary: bool) anyerror!core.model.Response {
        defer self.finished.set(self.client.io);
        return self.request.send(self.client, self.arena, if (summary) null else .{ .context = self, .text = delta }, self.report);
    }
    fn render(self: *Transport, editor: *Editor) !void {
        var local: [256]u8 = undefined;
        const n = blk: {
            self.mutex.lockUncancelable(self.client.io);
            defer self.mutex.unlock(self.client.io);
            if (!self.changed) return;
            @memcpy(local[0..self.len], self.preview[0..self.len]);
            self.changed = false;
            break :blk self.len;
        };
        var start: usize = 0;
        while (start < n and local[start] & 0xc0 == 0x80) start += 1;
        var preview = Editor{ .gpa = editor.gpa, .io = editor.io, .reader = editor.reader, .verbose = false };
        defer preview.deinit();
        try preview.insert(local[start..n]);
        try preview.draw("… ");
    }
};

const ShellJob = struct {
    finished: Io.Event = .unset,

    fn run(self: *ShellJob, io: Io, arena: Allocator, dir: Io.Dir, env: *const std.process.Environ.Map, args: core.thread.Shell) !core.shell.Output {
        defer self.finished.set(io);
        return core.shell.runLogged(arena, io, .cwd(), env, args, .trusted, dir);
    }
};

pub const Active = struct {
    editor: *Editor,
    session: *Session,

    pub fn request(self: Active, client: *std.http.Client, arena: Allocator, model_request: @import("transport.zig").Prepared, summary: bool, report: *http.Report) !core.model.Response {
        const editor = self.editor;
        const io = editor.io;
        const raw = try Raw.start(io);
        defer raw.stop(io);
        defer stdout().writeStreamingAll(io, "\r\x1b[2K") catch {};
        var job = Transport{ .client = client, .arena = arena, .request = model_request, .report = report };
        var future = try io.concurrent(Transport.run, .{ &job, summary });
        defer _ = future.cancel(io) catch {};
        const label = if (summary) "Compacting | Esc cancels  " else "Working | Esc cancels  ";
        try self.pump(label, &job, &job.finished, null);
        return future.await(io);
    }

    pub fn shell(self: Active, arena: Allocator, dir: Io.Dir, env: *const std.process.Environ.Map, call: core.thread.Invocation) !core.shell.Output {
        const io = self.editor.io;
        const raw = try Raw.start(io);
        defer raw.stop(io);
        defer stdout().writeStreamingAll(io, "\r\x1b[2K") catch {};
        var job = ShellJob{};
        var future = try io.concurrent(ShellJob.run, .{ &job, io, arena, dir, env, call.action.shell });
        defer _ = future.cancel(io) catch {};
        self.pump("Shell | Esc cancels  ", null, &job.finished, null) catch |err| {
            if (err != error.UserCancelled) return err;
            _ = try self.session.step(.{ .now_ms = @intCast(Io.Timestamp.now(io, .real).toMilliseconds()), .data = .{ .command = .{ .cancel = core.thread.TurnId.fromU64(self.session.thread.turn) } } });
            return future.cancel(io);
        };
        return future.await(io);
    }

    pub fn wait(self: Active, due_ms: u64, comptime label: []const u8) !void {
        const io = self.editor.io;
        const raw = try Raw.start(io);
        defer raw.stop(io);
        defer stdout().writeStreamingAll(io, "\r\x1b[2K") catch {};
        try self.pump(label ++ " | Esc cancels  ", null, null, due_ms);
    }

    fn pump(self: Active, label: []const u8, job: ?*Transport, finished: ?*Io.Event, due: ?u64) !void {
        const editor = self.editor;
        const io = editor.io;
        try editor.draw(label);
        var cols = columns();
        while (true) {
            if (finished) |done| {
                if (done.isSet()) break;
            } else if (Io.Timestamp.now(io, .real).toMilliseconds() >= due.?) break;
            if (!try ready(editor.reader, 25)) {
                const resized = columns();
                if (resized != cols) {
                    cols = resized;
                    try editor.draw(label);
                }
                if (editor.text.items.len == 0 and job != null) try job.?.render(editor);
                continue;
            }
            // Idle manual compaction must leave type-ahead for the next prompt.
            if (self.session.thread.phase == .idle) {
                const byte = try editor.reader.peekByte();
                if (byte != 3 and byte != 27 and byte != 15) break;
            }
            const action = try editor.key();
            switch (action) {
                .cancel, .exit => {
                    if (action == .exit) editor.exit_after_turn = true;
                    editor.reset();
                    return error.UserCancelled;
                },
                .toggle => try editor.toggle(),
                .edit => {},
                .submit => {
                    if (editor.text.items.len == 0) continue;
                    const line = try editor.take();
                    if (!line.pasted and std.mem.eql(u8, line.text, "/exit")) {
                        editor.exit_after_turn = true;
                    } else if (!line.pasted and std.mem.startsWith(u8, line.text, "/model ") and editor.model_change != null and self.session.thread.phase != .idle) {
                        const handler = editor.model_change.?;
                        const accepted = try handler.select(handler.context, self.session, line.text[7..]);
                        try stdout().writeStreamingAll(io, if (accepted) "\r\x1b[2KModel selected for the next request.\n" else "\r\x1b[2KModel unchanged. Check the model name and configuration.\n");
                    } else if (self.session.thread.phase == .idle or (!line.pasted and line.text[0] == '/')) {
                        try stdout().writeStreamingAll(io, "\r\x1b[2KWait for this operation to finish before entering commands.\n");
                    } else {
                        const id = try std.math.add(u64, self.session.thread.max_input_id, 1);
                        const effects = try self.session.step(.{ .now_ms = @intCast(Io.Timestamp.now(io, .real).toMilliseconds()), .data = .{ .command = .{ .prompt = .{ .id = core.thread.InputId.fromU64(id), .text = line.text } } } });
                        if (effects.len == 0 or effects[0] != .emit or effects[0].emit != .input_accepted) return error.UnexpectedEffect;
                        try stdout().writeStreamingAll(io, "\r\x1b[2KGuidance queued.\n");
                    }
                },
            }
            if (editor.reader.bufferedLen() == 0) try editor.draw(label);
        }
    }
};

test "draft editing preserves unicode boundaries, history and paste provenance" {
    if (!native) return error.SkipZigTest;
    const t = std.testing;
    var reader = Io.Reader.fixed("a中\x1b[D\x7f\r\x1b[200~/exit\x1b[201~\r\x1b[A\r");
    var editor = Editor{ .reader = &reader, .gpa = t.allocator, .io = t.io, .verbose = false };
    defer editor.deinit();
    while (try editor.key() != .submit) {}
    try t.expectEqualStrings("中", (try editor.take()).text);
    while (try editor.key() != .submit) {}
    const pasted = try editor.take();
    try t.expect(pasted.pasted);
    try t.expectEqualStrings("/exit", pasted.text);
    while (try editor.key() != .submit) {}
    try t.expect((try editor.take()).pasted);
    try editor.insert("/cont");
    try editor.complete();
    try t.expectEqualStrings("/context", editor.text.items);
}
