//! One foreground editor preserves drafts across host effects.
const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;
const interaction = @import("interaction.zig");
const core = @import("octoii_core");
const host = @import("octoii_host");
const stdin = Io.File.stdin;
const stdout = Io.File.stdout;
const native = @import("builtin").os.tag == .macos or @import("builtin").os.tag == .linux;
const limit = 1024 * 1024;
const commands = [_][]const u8{ "/new", "/resume", "/fork", "/gc", "/model", "/reasoning", "/compact", "/context", "/heuristics", "/unprocessed", "/mcp", "/cancel", "/login", "/logout", "/reload", "/help", "/exit" };
pub const Raw = struct {
    saved: if (native) std.posix.termios else void,
    pub fn start(io: Io) !Raw {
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
    pub fn stop(raw: Raw, io: Io) void {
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
const Action = enum { edit, submit, cancel, exit, progress };
pub const Line = struct { text: []const u8, pasted: bool = false };
pub const Editor = struct {
    gpa: Allocator,
    io: Io,
    reader: *Io.Reader,

    inbox: interaction.Inbox = .{},
    update: ?core.Ticket = null,
    status: [128]u8 = undefined,
    status_len: usize = 0,
    shown: [128]u8 = undefined,
    progress: ?core.ToolProgress = null,

    reporter: ?*@import("cli.zig").Reporter = null,
    idle: ?struct { context: *anyopaque, tick: *const fn (*anyopaque) anyerror!void } = null,
    responding: bool = false,
    exiting: bool = false,
    text: std.ArrayList(u8) = .empty,
    cursor: usize = 0,
    pasted: bool = false,
    paste: ?std.ArrayList(u8) = null,
    history: std.ArrayList(Line) = .empty,
    position: usize = 0,
    draft: ?Line = null,
    pub fn emitProgress(ctx: *anyopaque, io: Io, event: core.ToolProgress) void {
        const self: *Editor = @ptrCast(@alignCast(ctx));
        if (event.output.len > self.status.len) return;
        self.inbox.mutex.lockUncancelable(io);
        defer self.inbox.mutex.unlock(io);
        self.update = event.ticket;
        @memcpy(self.status[0..event.output.len], event.output);
        self.status_len = event.output.len;
    }

    fn takeProgress(self: *Editor) bool {
        self.inbox.mutex.lockUncancelable(self.io);
        defer self.inbox.mutex.unlock(self.io);
        const ticket = self.update orelse return false;
        self.update = null;
        @memcpy(self.shown[0..self.status_len], self.status[0..self.status_len]);
        self.progress = .{ .ticket = ticket, .output = self.shown[0..self.status_len] };
        return true;
    }

    pub fn deinit(self: *Editor) void {
        if (self.paste) |*bytes| bytes.deinit(self.gpa);
        self.text.deinit(self.gpa);
        for (self.history.items) |line| self.gpa.free(line.text);
        self.history.deinit(self.gpa);
        if (self.draft) |d| self.gpa.free(d.text);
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
        if (self.text.items.len == 0) {
            self.reset();
            return .{ .text = "" };
        }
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
            self.paste = .empty;
        }
        return .edit;
    }
    // Never block completion of a host effect waiting for the paste terminator.
    fn pasteByte(self: *Editor, byte: u8) !Action {
        const end = "\x1b[201~";
        const paste = &self.paste.?;
        if (paste.items.len >= limit - self.text.items.len + end.len) return error.InputTooLong;
        try paste.append(self.gpa, byte);
        if (std.mem.endsWith(u8, paste.items, end)) {
            const body = paste.items[0 .. paste.items.len - end.len];
            if (!std.unicode.utf8ValidateSlice(body)) return error.InvalidInput;
            try self.insert(body);
            self.pasted = true;
            paste.deinit(self.gpa);
            self.paste = null;
        }
        return .edit;
    }
    fn key(self: *Editor) !Action {
        const c = self.reader.takeByte() catch |err| switch (err) {
            error.EndOfStream => return .exit,
            else => return err,
        };
        if (self.paste != null) return self.pasteByte(c);
        switch (c) {
            1 => self.cursor = 0,
            5 => self.cursor = self.text.items.len,
            3 => if (self.text.items.len == 0) return .cancel else self.reset(),
            4 => if (self.text.items.len == 0) return .exit else self.remove(self.cursor, next(self.text.items, self.cursor)),
            8, 127 => self.remove(previous(self.text.items, self.cursor), self.cursor),
            9 => try self.complete(),
            10, 13 => return .submit,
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

    fn secretByte(self: *Editor) !u8 {
        const byte = try self.reader.peekByte();
        self.reader.buffer[self.reader.seek] = 0;
        self.reader.toss(1);
        return byte;
    }

    /// Raw mode already disables echo. Keep credentials out of editing history,
    /// including on an aborted or invalid paste.
    pub fn waitForLogin(self: *Editor, done: *const Io.Event) !void {
        const start = Io.Clock.Timestamp.now(self.io, .awake);
        while (!done.isSet()) {
            if (start.durationTo(Io.Clock.Timestamp.now(self.io, .awake)).raw.toMilliseconds() >= 180000) return error.OAuthTimeout;
            if (try ready(self.reader, 50)) switch (try self.reader.takeByte()) {
                3, 4, 27 => return error.LoginCancelled,
                else => {},
            };
        }
    }

    pub fn secret(self: *Editor, buf: *[4096]u8) !?[]const u8 {
        defer stdout().writeStreamingAll(self.io, "\n") catch {};
        var len: usize = 0;
        var pasted = false;
        var invalid = false;
        var marker_index: ?usize = null;
        while (true) {
            const c = try self.secretByte();
            if (marker_index) |i| {
                const marker = if (pasted) "[201~" else "[200~";
                if (marker[i] == c) {
                    if (i + 1 == marker.len) {
                        pasted = !pasted;
                        marker_index = null;
                    } else marker_index = i + 1;
                    continue;
                }
                // Drain invalid input in hidden mode, including the rest of a
                // malformed paste. Never return its suffix to the editor.
                invalid = true;
                marker_index = null;
            }
            if (c == 27) {
                if (!pasted and !try ready(self.reader, 40)) return null;
                marker_index = 0;
                continue;
            }
            if (!pasted) switch (c) {
                3, 4 => return null,
                8, 127 => {
                    len -|= 1;
                    continue;
                },
                10, 13 => {
                    if (invalid) return error.InvalidCredentials;
                    return if (len == 0) null else buf[0..len];
                },
                else => {},
            };
            if (c <= 32 or c >= 127 or len == buf.len) {
                invalid = true;
                continue;
            }
            buf[len] = c;
            len += 1;
        }
    }

    pub fn controls(self: *Editor) host.driver.Controls {
        const displayed = if (self.reporter) |r| !r.json and (r.verbose or r.interactive) else false;
        return .{ .context = self, .wait = wait, .poll = poll, .notice = notice, .progress = emitProgress, .guidance_displayed = displayed };
    }

    fn notice(ctx: *anyopaque, message: []const u8) !void {
        const self: *Editor = @ptrCast(@alignCast(ctx));
        try stdout().writeStreamingAll(self.io, message);
        try stdout().writeStreamingAll(self.io, "\n");
    }

    fn wait(ctx: *anyopaque, done: *const Io.Event) !?host.driver.Control {
        const self: *Editor = @ptrCast(@alignCast(ctx));
        return self.readControl(done);
    }

    fn poll(ctx: *anyopaque) !?host.driver.Control {
        const self: *Editor = @ptrCast(@alignCast(ctx));
        if (!try ready(self.reader, 0)) return null;
        return self.readControl(null);
    }

    fn readControl(self: *Editor, done: ?*const Io.Event) !?host.driver.Control {
        while (done == null or !done.?.isSet()) {
            const action = try self.read("Working | Esc cancels  ", done, done == null);
            switch (action) {
                .exit, .cancel => return .cancel,
                .edit => return null,
                .progress => return .{ .progress = self.progress.? },
                .submit => {
                    const line = try self.take();
                    const text = std.mem.trim(u8, line.text, " \t\r");
                    if (text.len == 0) {
                        if (done == null) return null;
                        continue;
                    }
                    if (!line.pasted and text[0] == '/') {
                        if (std.mem.startsWith(u8, text, "/model ")) return .{ .model = std.mem.trim(u8, text[7..], " ") };
                        if (std.mem.eql(u8, text, "/compact")) return .compact;
                        try notice(self, "Busy. Enter adds guidance, /compact requests a summary, Esc cancels.");
                        if (done == null) return null;
                        continue;
                    }
                    return .{ .prompt = text };
                },
            }
        }
        return null;
    }

    pub fn readLine(self: *Editor, prefix: []const u8) !?Line {
        if (self.exiting) return null;
        return switch (try self.read(prefix, null, false)) {
            .exit => null,
            .submit => try self.take(),
            else => unreachable,
        };
    }

    pub fn response(self: *Editor, prefix: []const u8, stop: *const Io.Event) !?[]const u8 {
        self.reset();
        if (stop.isSet()) return null;
        if (try self.read(prefix, stop, false) != .submit or stop.isSet()) return null;
        return std.mem.trim(u8, self.text.items, " \t\r");
    }

    fn interact(self: *Editor, pending: *interaction.Pending) anyerror!void {
        defer self.inbox.release(self.io);
        var form = Editor{ .io = self.io, .reader = self.reader, .gpa = self.gpa, .responding = true };
        defer form.deinit();
        pending.answer = try interaction.present(&form, pending);
    }

    fn read(self: *Editor, prefix: []const u8, done: ?*const Io.Event, polling: bool) !Action {
        var budget: usize = 256;
        try self.draw(prefix);
        var cols = columns();
        while (true) {
            if (done) |event| if (event.isSet()) {
                try stdout().writeStreamingAll(self.io, "\r\x1b[2K");
                return .edit;
            };
            if (done != null and !self.responding and self.paste == null) {
                if (self.takeProgress()) {
                    try stdout().writeStreamingAll(self.io, "\r\x1b[2K");
                    return .progress;
                }
                if (self.inbox.claim(self.io)) |pending| {
                    try self.interact(pending);
                    try self.draw(prefix);
                    continue;
                }
            }
            if (polling) {
                if (budget == 0 or !try ready(self.reader, 0)) {
                    try stdout().writeStreamingAll(self.io, "\r\x1b[2K");
                    return .edit;
                }
                budget -= 1;
            } else if (!try ready(self.reader, if (done != null) 20 else 150)) {
                if (done == null) {
                    if (self.idle) |idle| try idle.tick(idle.context);
                }
                const resized = columns();
                if (resized != cols) {
                    cols = resized;
                    try self.draw(prefix);
                }
                continue;
            }
            if (self.reporter) |reporter| {
                if (self.paste == null and (self.reader.peekByte() catch 0) == 15) {
                    self.reader.toss(1);
                    try stdout().writeStreamingAll(self.io, "\r\x1b[2K");
                    try reporter.toggle();
                    try self.draw(prefix);
                    continue;
                }
            }
            switch (try self.key()) {
                .submit => {
                    try self.redraw(prefix, false);
                    try stdout().writeStreamingAll(self.io, "\n");
                    return .submit;
                },
                .exit => {
                    self.exiting = true;
                    try stdout().writeStreamingAll(self.io, "\n");
                    return .exit;
                },
                .cancel => {
                    if (polling or done != null) {
                        try stdout().writeStreamingAll(self.io, "\r\x1b[2K");
                        return .cancel;
                    }
                    self.reset();
                },
                .edit, .progress => {},
            }
            if (self.reader.bufferedLen() == 0) try self.redraw(prefix, false);
        }
    }
};

test "Unicode editing, command completion and history preserve drafts and pasted text" {
    var input = Io.Reader.fixed("a猫b\x1b[D\x7f\n\x1b[200~/exit\nmore\x1b[201~\n");
    var editor: Editor = .{ .io = std.testing.io, .gpa = std.testing.allocator, .reader = &input };
    defer editor.deinit();
    while (try editor.key() != .submit) {}
    try std.testing.expectEqualStrings("ab", (try editor.take()).text);
    while (try editor.key() != .submit) {}
    const paste = try editor.take();
    try std.testing.expect(paste.pasted);
    try std.testing.expectEqualStrings("/exit\nmore", paste.text);
    try editor.insert("/res");
    try editor.browse(true);
    try std.testing.expect(editor.pasted);
    try editor.browse(false);
    try std.testing.expect(!editor.pasted);
    try editor.complete();
    try std.testing.expectEqualStrings("/resume", editor.text.items);
}
