//! Streaming ECMA-48 OSC byte-stream filter (`OscStreamFilter`) separating clean
//! terminal passthrough bytes from typed `StreamEvent` projections with bounded buffering.

const std = @import("std");
const open_osc = @import("open_osc.zig");
const osc7900 = @import("osc7900.zig");
const osc7901 = @import("osc7901.zig");

pub const MAX_OSC_FRAME_BYTES: usize = 16 * 1024;
pub const MAX_OSC_CODE_BYTES: usize = 16;

pub const StreamEvent = union(enum) {
    osc133: open_osc.Osc133,
    osc7: open_osc.Osc7,
    osc8: open_osc.Osc8,
    osc52: open_osc.Osc52,
    osc9_4: open_osc.Osc9_4,
    osc7501: open_osc.Osc7501,
    osc7577: open_osc.Osc7577,
    osc7900: osc7900.Osc7900Event,
    osc7901: osc7901.Osc7901Message,

    pub fn deinit(self: *StreamEvent, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .osc133 => |*v| v.deinit(gpa),
            .osc7 => |*v| v.deinit(gpa),
            .osc8 => |*v| v.deinit(gpa),
            .osc52 => |*v| v.deinit(gpa),
            .osc9_4 => {},
            .osc7501 => |*v| v.deinit(gpa),
            .osc7577 => |*v| v.deinit(gpa),
            .osc7900 => |*v| v.deinit(gpa),
            .osc7901 => |*v| v.deinit(gpa),
        }
        self.* = undefined;
    }
};

pub const FeedResult = struct {
    clean_output: []u8,
    events: []StreamEvent,

    pub fn deinit(self: *FeedResult, gpa: std.mem.Allocator) void {
        gpa.free(self.clean_output);
        if (self.events.len > 0) {
            for (self.events) |*ev| ev.deinit(gpa);
            gpa.free(self.events);
        }
        self.* = undefined;
    }
};

pub const FilterConfig = struct {
    osc7901_token: ?[]const u8 = null,
    osc7577_token: ?[]const u8 = null,
    /// When `true` (default), `OSC 7577` without a verified HMAC token is dropped.
    require_7577_hmac: bool = true,
    /// Whether valid `OSC 52` clipboard writes pass through to `clean_output` (`?` reads are ALWAYS dropped).
    passthrough_osc52_writes: bool = true,
};

/// Streaming byte-by-byte OSC filter safe across arbitrary `read()` chunk splits.
/// Private control sequences (`7900`, `7901`, `7577`) and forbidden/malformed sequences
/// (`OSC 52;?`, oversized frames) are stripped from `clean_output`.
pub const OscStreamFilter = struct {
    const State = enum {
        ground,
        esc,
        osc_num,
        osc_payload,
        osc_esc,
        osc_discard,
        osc_discard_esc,
    };

    cfg: FilterConfig = .{},
    state: State = .ground,
    code_buf: [MAX_OSC_CODE_BYTES]u8 = undefined,
    code_len: usize = 0,
    has_semicolon: bool = false,
    payload_buf: std.ArrayList(u8) = .empty,

    pub fn init(cfg: FilterConfig) OscStreamFilter {
        return .{ .cfg = cfg };
    }

    pub fn deinit(self: *OscStreamFilter, gpa: std.mem.Allocator) void {
        self.payload_buf.deinit(gpa);
        self.* = undefined;
    }

    pub fn reset(self: *OscStreamFilter) void {
        self.state = .ground;
        self.code_len = 0;
        self.has_semicolon = false;
        self.payload_buf.clearRetainingCapacity();
    }

    pub fn feed(
        self: *OscStreamFilter,
        gpa: std.mem.Allocator,
        chunk: []const u8,
    ) std.mem.Allocator.Error!FeedResult {
        var clean: std.ArrayList(u8) = .empty;
        errdefer clean.deinit(gpa);

        var events: std.ArrayList(StreamEvent) = .empty;
        errdefer {
            for (events.items) |*ev| ev.deinit(gpa);
            events.deinit(gpa);
        }

        for (chunk) |b| {
            try self.stepByte(gpa, b, &clean, &events);
        }

        return .{
            .clean_output = try clean.toOwnedSlice(gpa),
            .events = try events.toOwnedSlice(gpa),
        };
    }

    /// Flushes any solitary pending ESC byte at EOF and resets the state machine.
    pub fn flush(self: *OscStreamFilter, gpa: std.mem.Allocator) std.mem.Allocator.Error![]u8 {
        var clean: std.ArrayList(u8) = .empty;
        errdefer clean.deinit(gpa);
        if (self.state == .esc) {
            try clean.append(gpa, 0x1b);
        }
        self.reset();
        return try clean.toOwnedSlice(gpa);
    }

    fn stepByte(
        self: *OscStreamFilter,
        gpa: std.mem.Allocator,
        b: u8,
        clean: *std.ArrayList(u8),
        events: *std.ArrayList(StreamEvent),
    ) std.mem.Allocator.Error!void {
        switch (self.state) {
            .ground => {
                if (b == 0x1b) {
                    self.state = .esc;
                } else {
                    try clean.append(gpa, b);
                }
            },
            .esc => {
                if (b == ']') {
                    self.state = .osc_num;
                    self.code_len = 0;
                    self.payload_buf.clearRetainingCapacity();
                } else if (b == 0x1b) {
                    try clean.append(gpa, 0x1b);
                    self.state = .esc;
                } else {
                    try clean.append(gpa, 0x1b);
                    try clean.append(gpa, b);
                    self.state = .ground;
                }
            },
            .osc_num => {
                if (b == 0x18 or b == 0x1a) {
                    // CAN / SUB immediately aborts malformed OSC.
                    self.reset();
                } else if (b == 0x07) {
                    try self.finishOsc(gpa, true, clean, events);
                    self.reset();
                } else if (b == 0x1b) {
                    self.state = .osc_esc;
                } else if (b == ';') {
                    self.has_semicolon = true;
                    self.state = .osc_payload;
                } else if (b >= '0' and b <= '9' and self.code_len < MAX_OSC_CODE_BYTES) {
                    self.code_buf[self.code_len] = b;
                    self.code_len += 1;
                } else {
                    // Non-numeric / oversized OSC code: safely discard abnormal header or flush passthrough
                    if (self.code_len + 3 > MAX_OSC_FRAME_BYTES) {
                        self.reset();
                    } else {
                        // Unknown non-numeric OSC header -> fall back to clean passthrough of prefix
                        try clean.appendSlice(gpa, "\x1b]");
                        try clean.appendSlice(gpa, self.code_buf[0..self.code_len]);
                        try clean.append(gpa, b);
                        self.reset();
                    }
                }
            },
            .osc_payload => {
                if (b == 0x18 or b == 0x1a) {
                    self.reset();
                } else if (b == 0x07) {
                    try self.finishOsc(gpa, true, clean, events);
                    self.reset();
                } else if (b == 0x1b) {
                    self.state = .osc_esc;
                } else {
                    const total_len = 2 + self.code_len + 1 + self.payload_buf.items.len + 1;
                    if (total_len > MAX_OSC_FRAME_BYTES) {
                        // Hard cap exceeded: clear buffer and discard remaining bytes until BEL/ST/CAN/SUB.
                        self.payload_buf.clearRetainingCapacity();
                        self.code_len = 0;
                        self.has_semicolon = false;
                        self.state = .osc_discard;
                    } else {
                        try self.payload_buf.append(gpa, b);
                    }
                }
            },
            .osc_esc => {
                if (b == '\\') {
                    try self.finishOsc(gpa, false, clean, events);
                    self.reset();
                } else if (b == 0x18 or b == 0x1a) {
                    self.reset();
                } else {
                    // Unexpected ESC inside OSC: discard incomplete OSC and re-handle from `.esc`!
                    self.reset();
                    self.state = .esc;
                    try self.stepByte(gpa, b, clean, events);
                }
            },
            .osc_discard => {
                if (b == 0x07 or b == 0x18 or b == 0x1a) {
                    self.reset();
                } else if (b == 0x1b) {
                    self.state = .osc_discard_esc;
                }
            },
            .osc_discard_esc => {
                if (b == '\\' or b == 0x18 or b == 0x1a) {
                    self.reset();
                } else {
                    // Unexpected ESC inside discarded OSC: terminate discard and re-handle from `.esc`.
                    self.reset();
                    self.state = .esc;
                    try self.stepByte(gpa, b, clean, events);
                }
            },
        }
    }

    fn finishOsc(
        self: *OscStreamFilter,
        gpa: std.mem.Allocator,
        is_bel: bool,
        clean: *std.ArrayList(u8),
        events: *std.ArrayList(StreamEvent),
    ) std.mem.Allocator.Error!void {
        const code_str = self.code_buf[0..self.code_len];
        const payload = self.payload_buf.items;

        if (code_str.len == 0) {
            try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
            return;
        }
        const code = std.fmt.parseInt(u32, code_str, 10) catch {
            try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
            return;
        };

        switch (code) {
            7900 => {
                // Always stripped from clean terminal output.
                if (osc7900.parse(gpa, payload)) |ev| {
                    var owned = ev;
                    errdefer owned.deinit(gpa);
                    try events.append(gpa, .{ .osc7900 = owned });
                } else |_| {}
            },
            7901 => {
                // Always stripped from clean terminal output; only emit if HMAC verified.
                if (self.cfg.osc7901_token) |tok| {
                    if (osc7901.parseAndVerify(gpa, payload, tok)) |msg| {
                        var owned = msg;
                        errdefer owned.deinit(gpa);
                        try events.append(gpa, .{ .osc7901 = owned });
                    } else |_| {}
                }
            },
            7577 => {
                // Always stripped from clean terminal output; require HMAC when configured or forced.
                const can_parse = self.cfg.osc7577_token != null or !self.cfg.require_7577_hmac;
                if (can_parse) {
                    if (open_osc.parseOsc7577(gpa, payload, self.cfg.osc7577_token)) |rec| {
                        var owned = rec;
                        errdefer owned.deinit(gpa);
                        try events.append(gpa, .{ .osc7577 = owned });
                    } else |_| {}
                }
            },
            133, 633 => {
                if (open_osc.parseOsc133(gpa, payload)) |ev| {
                    var owned = ev;
                    errdefer owned.deinit(gpa);
                    try events.append(gpa, .{ .osc133 = owned });
                } else |_| {}
                try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
            },
            7 => {
                if (open_osc.parseOsc7(gpa, payload)) |ev| {
                    var owned = ev;
                    errdefer owned.deinit(gpa);
                    try events.append(gpa, .{ .osc7 = owned });
                } else |_| {}
                try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
            },
            8 => {
                if (open_osc.parseOsc8(gpa, payload)) |ev| {
                    var owned = ev;
                    errdefer owned.deinit(gpa);
                    try events.append(gpa, .{ .osc8 = owned });
                    try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
                } else |_| {
                    // Drop dangerous URI schemes (e.g. javascript:) and malformed OSC 8 frames.
                }
            },
            52 => {
                if (open_osc.parseOsc52(gpa, payload)) |ev| {
                    var owned = ev;
                    errdefer owned.deinit(gpa);
                    try events.append(gpa, .{ .osc52 = owned });
                    if (self.cfg.passthrough_osc52_writes) {
                        try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
                    }
                } else |_| {
                    // Drop forbidden OSC 52;? read queries and malformed/oversized clipboard frames.
                }
            },
            9 => {
                if (std.mem.startsWith(u8, payload, "4;")) {
                    if (open_osc.parseOsc9_4(payload)) |ev| {
                        try events.append(gpa, .{ .osc9_4 = ev });
                    } else |_| {}
                }
                try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
            },
            7501 => {
                if (open_osc.parseOsc7501(gpa, payload)) |ev| {
                    var owned = ev;
                    errdefer owned.deinit(gpa);
                    try events.append(gpa, .{ .osc7501 = owned });
                } else |_| {}
                try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
            },
            else => {
                try emitRawOsc(clean, gpa, code_str, self.has_semicolon, payload, is_bel);
            },
        }
    }

    fn emitRawOsc(
        clean: *std.ArrayList(u8),
        gpa: std.mem.Allocator,
        code_str: []const u8,
        has_semicolon: bool,
        payload: []const u8,
        is_bel: bool,
    ) std.mem.Allocator.Error!void {
        try clean.appendSlice(gpa, "\x1b]");
        try clean.appendSlice(gpa, code_str);
        if (has_semicolon) {
            try clean.append(gpa, ';');
            try clean.appendSlice(gpa, payload);
        }
        if (is_bel) {
            try clean.append(gpa, 0x07);
        } else {
            try clean.appendSlice(gpa, "\x1b\\");
        }
    }
};

test "OscStreamFilter strips private 7900/7901/7577 and OSC 52 reads across arbitrary 1-byte chunks" {
    const gpa = std.testing.allocator;
    const tok7901 = "0123456789abcdef0123456789abcdef";
    const tok7577 = "fedcba9876543210fedcba9876543210";

    const mac7577 = open_osc.computeHmacHex(open_osc.OSC7577_DOMAIN, tok7577, "tool=agent:id=r1");

    const stream = try std.fmt.allocPrint(
        gpa,
        "before " ++
            "\x1b]133;A\x07" ++
            "\x1b]7900;t=badge:k=model:v=b3B1cy00:scope=cmd\x1b\\" ++
            "\x1b]7901;id=m1:to=in_42:body=SGVsbG8gZnJvbSBhZ2VudA:refs=ZmlsZTovLy90bXAvY2hhcnQucG5n;image/png:mac=7efda37a4deecebba3750f3009c75ccea59ea8a336722d3b983bebe15a67d307\x1b\\" ++
            "\x1b]7901;id=evil:body=SGk:mac=0000000000000000000000000000000000000000000000000000000000000000\x07" ++
            "\x1b]7577;tool=agent:id=r1:mac={s}\x1b\\" ++
            "\x1b]52;c;?\x07" ++
            "\x1b]9;4;1;50\x07" ++
            " after",
        .{mac7577},
    );
    defer gpa.free(stream);

    var filter = OscStreamFilter.init(.{
        .osc7901_token = tok7901,
        .osc7577_token = tok7577,
    });
    defer filter.deinit(gpa);

    var total_clean: std.ArrayList(u8) = .empty;
    defer total_clean.deinit(gpa);
    var total_events: std.ArrayList(StreamEvent) = .empty;
    defer {
        for (total_events.items) |*ev| ev.deinit(gpa);
        total_events.deinit(gpa);
    }

    // Feed 1 byte at a time to stress chunk splitting across ESC, BEL, ESC \
    for (0..stream.len) |i| {
        var res = try filter.feed(gpa, stream[i .. i + 1]);
        defer res.deinit(gpa);
        try total_clean.appendSlice(gpa, res.clean_output);
        for (res.events) |*ev| {
            try total_events.append(gpa, ev.*);
            // Ownership transferred to total_events; mark slot void-like by swapping or reset
        }
        // Clear moved items so res.deinit doesn't double-free
        if (res.events.len > 0) {
            gpa.free(res.events);
            res.events = &.{};
        }
    }

    try std.testing.expectEqualStrings(
        "before \x1b]133;A\x07\x1b]9;4;1;50\x07 after",
        total_clean.items,
    );
    try std.testing.expectEqual(@as(usize, 5), total_events.items.len);
    try std.testing.expectEqual(open_osc.Osc133Phase.prompt_start, total_events.items[0].osc133.phase);
    try std.testing.expectEqualStrings("model", total_events.items[1].osc7900.badge.key.?);
    try std.testing.expectEqualStrings("m1", total_events.items[2].osc7901.id);
    try std.testing.expectEqualStrings("r1", total_events.items[3].osc7577.resume_id);
    try std.testing.expectEqual(@as(?u8, 50), total_events.items[4].osc9_4.progress);
}

test "OscStreamFilter enforces 16 KiB frame cap and aborts on CAN/SUB without leaks" {
    const gpa = std.testing.allocator;
    var filter = OscStreamFilter.init(.{});
    defer filter.deinit(gpa);

    // Oversized OSC > 16 KiB gets completely discarded until BEL/ST without leaking tail garbage
    var big = try gpa.alloc(u8, MAX_OSC_FRAME_BYTES + 256 + 1 + 4);
    defer gpa.free(big);
    @memcpy(big[0..7], "\x1b]7900;");
    @memset(big[7 .. MAX_OSC_FRAME_BYTES + 256], 'A');
    big[MAX_OSC_FRAME_BYTES + 256] = 0x07;
    @memcpy(big[MAX_OSC_FRAME_BYTES + 257 ..], "tail");

    var res1 = try filter.feed(gpa, big);
    defer res1.deinit(gpa);
    try std.testing.expectEqual(@as(usize, 0), res1.events.len);
    try std.testing.expectEqualStrings("tail", res1.clean_output);

    // Dangerous OSC 8 javascript: hyperlink is stripped and never emitted to clean_output
    var res_xss = try filter.feed(gpa, "ok\x1b]8;;javascript:alert(1)\x07click\x1b]8;;\x07!");
    defer res_xss.deinit(gpa);
    try std.testing.expectEqualStrings("okclick\x1b]8;;\x07!", res_xss.clean_output);
    try std.testing.expectEqual(@as(usize, 1), res_xss.events.len);

    // CAN aborts mid-OSC and normal text resumes
    var res2 = try filter.feed(gpa, "\x1b]7900;t=badge:k=x\x18normal");
    defer res2.deinit(gpa);
    try std.testing.expectEqualStrings("normal", res2.clean_output);
    try std.testing.expectEqual(@as(usize, 0), res2.events.len);
}

test "fuzz OscStreamFilter across arbitrary chunk splits with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            const data = buf[0..n];

            var filter = OscStreamFilter.init(.{
                .osc7901_token = "0123456789abcdef0123456789abcdef",
                .osc7577_token = "fedcba9876543210fedcba9876543210",
            });
            defer filter.deinit(gpa);

            const split_at = if (n > 0) @as(usize, data[0]) % (n + 1) else 0;
            var r1 = try filter.feed(gpa, data[0..split_at]);
            defer r1.deinit(gpa);
            var r2 = try filter.feed(gpa, data[split_at..]);
            defer r2.deinit(gpa);
            const tail = try filter.flush(gpa);
            defer gpa.free(tail);
        }
    }.testOne, .{});
}
