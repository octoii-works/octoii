//! RFC-0001 §2: `OSC 7900` Program Semantics Protocol parser & validator
//! (`badge`, `region`, `prompt`, `activity`, `resume`, `title`).
//!
//! Pure, bounded, zero-ambient-I/O parser: unknown keys and unknown `t=` types are ignored
//! for forward evolution, while malformed framing/control bytes/over-limit items are rejected.

const std = @import("std");
const open_osc = @import("open_osc.zig");

pub const MAX_OSC7900_PAYLOAD_BYTES: usize = 16 * 1024;
pub const MAX_PROMPT_ITEMS: usize = 6;
pub const MAX_PROMPT_SEND_BYTES: usize = 64;
pub const MAX_PROMPT_SUBMIT_BYTES: usize = 4;

pub const ParseError = error{
    InvalidFormat,
    InvalidKey,
    InvalidUtf8,
    InvalidBase64,
    PayloadTooLarge,
    TooManyItems,
    UnknownType,
    OutOfMemory,
};

pub const BadgeScope = enum { cmd, shell };
pub const BadgeStyle = enum { default, info, warn, err };
pub const RegionOp = enum { start, end };
pub const RegionStatus = enum { ok, err, cancel };
pub const PromptInput = enum { none, text, number, secret };
pub const PromptItemStyle = enum { default, primary, danger };
pub const PromptItemMode = enum { send, prefill };

pub const PromptItem = struct {
    label: []const u8,
    send: []const u8,
    style: PromptItemStyle = .default,
    mode: PromptItemMode = .send,

    pub fn deinit(self: *PromptItem, gpa: std.mem.Allocator) void {
        gpa.free(self.label);
        gpa.free(self.send);
        self.* = undefined;
    }
};

pub const BadgeEvent = struct {
    key: ?[]const u8 = null,
    value: ?[]const u8 = null,
    scope: BadgeScope = .cmd,
    style: BadgeStyle = .default,
    clear: bool = false,

    pub fn deinit(self: *BadgeEvent, gpa: std.mem.Allocator) void {
        if (self.key) |k| gpa.free(k);
        if (self.value) |v| gpa.free(v);
        self.* = undefined;
    }
};

pub const RegionEvent = struct {
    op: RegionOp,
    id: []const u8,
    kind: []const u8,
    title: ?[]const u8 = null,
    status: ?RegionStatus = null,
    ref_uri: ?[]const u8 = null,

    pub fn deinit(self: *RegionEvent, gpa: std.mem.Allocator) void {
        gpa.free(self.id);
        gpa.free(self.kind);
        if (self.title) |t| gpa.free(t);
        if (self.ref_uri) |r| gpa.free(r);
        self.* = undefined;
    }
};

pub const PromptEvent = struct {
    id: []const u8,
    clear: bool = false,
    input: PromptInput = .none,
    placeholder: ?[]const u8 = null,
    submit: []const u8,
    items: []PromptItem = &.{},

    pub fn deinit(self: *PromptEvent, gpa: std.mem.Allocator) void {
        gpa.free(self.id);
        if (self.placeholder) |p| gpa.free(p);
        gpa.free(self.submit);
        if (self.items.len > 0) {
            for (self.items) |*item| item.deinit(gpa);
            gpa.free(self.items);
        }
        self.* = undefined;
    }
};

pub const ActivityEvent = struct {
    state: open_osc.ProgramState,
    kind: ?[]const u8 = null,
    progress: ?u8 = null,
    summary: ?[]const u8 = null,

    pub fn deinit(self: *ActivityEvent, gpa: std.mem.Allocator) void {
        if (self.kind) |k| gpa.free(k);
        if (self.summary) |s| gpa.free(s);
        self.* = undefined;
    }
};

pub const ResumeEvent = struct {
    tool: []const u8,
    resume_id: []const u8,

    pub fn deinit(self: *ResumeEvent, gpa: std.mem.Allocator) void {
        gpa.free(self.tool);
        gpa.free(self.resume_id);
        self.* = undefined;
    }
};

pub const TitleEvent = struct {
    title: []const u8,

    pub fn deinit(self: *TitleEvent, gpa: std.mem.Allocator) void {
        gpa.free(self.title);
        self.* = undefined;
    }
};

pub const Osc7900Event = union(enum) {
    badge: BadgeEvent,
    region: RegionEvent,
    prompt: PromptEvent,
    activity: ActivityEvent,
    @"resume": ResumeEvent,
    title: TitleEvent,

    pub fn deinit(self: *Osc7900Event, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .badge => |*b| b.deinit(gpa),
            .region => |*r| r.deinit(gpa),
            .prompt => |*p| p.deinit(gpa),
            .activity => |*a| a.deinit(gpa),
            .@"resume" => |*r| r.deinit(gpa),
            .title => |*t| t.deinit(gpa),
        }
        self.* = undefined;
    }
};

/// Parses an `OSC 7900` payload (`t=...:k=v:...`).
pub fn parse(gpa: std.mem.Allocator, payload: []const u8) ParseError!Osc7900Event {
    if (payload.len == 0 or payload.len > MAX_OSC7900_PAYLOAD_BYTES) return error.PayloadTooLarge;

    // Pass 1: validate RFC-0001 §1.1 lexical grammar & extract type `t=`.
    var kind_str: ?[]const u8 = null;
    var pair_it = std.mem.splitScalar(u8, payload, ':');
    while (pair_it.next()) |pair| {
        const eq_idx = std.mem.indexOfScalar(u8, pair, '=') orelse return error.InvalidFormat;
        const k = pair[0..eq_idx];
        const v = pair[eq_idx + 1 ..];
        if (!isValidLexicalKey(k) or !isValidLexicalValue(v)) return error.InvalidFormat;
        if (std.mem.eql(u8, k, "t")) kind_str = v;
    }

    const kind = kind_str orelse return error.InvalidFormat;
    if (!std.mem.eql(u8, kind, "badge")) {
        var ver_it = std.mem.splitScalar(u8, payload, ':');
        while (ver_it.next()) |pair| {
            const eq_idx = std.mem.indexOfScalar(u8, pair, '=').?;
            if (std.mem.eql(u8, pair[0..eq_idx], "v") and !std.mem.eql(u8, pair[eq_idx + 1 ..], "1")) {
                return error.InvalidFormat;
            }
        }
    }
    if (std.mem.eql(u8, kind, "badge")) return .{ .badge = try parseBadge(gpa, payload) };
    if (std.mem.eql(u8, kind, "region")) return .{ .region = try parseRegion(gpa, payload) };
    if (std.mem.eql(u8, kind, "prompt")) return .{ .prompt = try parsePrompt(gpa, payload) };
    if (std.mem.eql(u8, kind, "activity")) return .{ .activity = try parseActivity(gpa, payload) };
    if (std.mem.eql(u8, kind, "resume")) return .{ .@"resume" = try parseResume(gpa, payload) };
    if (std.mem.eql(u8, kind, "title")) return .{ .title = try parseTitle(gpa, payload) };
    return error.UnknownType;
}

fn parseBadge(gpa: std.mem.Allocator, payload: []const u8) ParseError!BadgeEvent {
    var ev: BadgeEvent = .{};
    errdefer ev.deinit(gpa);

    var it = std.mem.splitScalar(u8, payload, ':');
    while (it.next()) |pair| {
        const eq = std.mem.indexOfScalar(u8, pair, '=').?;
        const k = pair[0..eq];
        const v = pair[eq + 1 ..];
        if (std.mem.eql(u8, k, "k")) {
            if (v.len > 64 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (ev.key) |old| gpa.free(old);
            ev.key = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "v")) {
            // Length-1 `"1"` is mathematically impossible in Base64url, so `v=1` unambiguously
            // denotes the optional RFC-0001 protocol version rather than a badge value.
            if (std.mem.eql(u8, v, "1")) continue;
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            if (ev.value) |old| gpa.free(old);
            ev.value = decoded;
        } else if (std.mem.eql(u8, k, "scope")) {
            if (std.mem.eql(u8, v, "cmd")) {
                ev.scope = .cmd;
            } else if (std.mem.eql(u8, v, "shell")) {
                ev.scope = .shell;
            } else return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "style")) {
            if (std.mem.eql(u8, v, "default")) {
                ev.style = .default;
            } else if (std.mem.eql(u8, v, "info")) {
                ev.style = .info;
            } else if (std.mem.eql(u8, v, "warn")) {
                ev.style = .warn;
            } else if (std.mem.eql(u8, v, "err")) {
                ev.style = .err;
            } else return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "clear")) {
            if (std.mem.eql(u8, v, "1")) {
                ev.clear = true;
            } else if (std.mem.eql(u8, v, "0")) {
                ev.clear = false;
            } else return error.InvalidFormat;
        }
    }
    if (!ev.clear and (ev.key == null or ev.value == null)) return error.InvalidFormat;
    return ev;
}

fn parseRegion(gpa: std.mem.Allocator, payload: []const u8) ParseError!RegionEvent {
    var op: ?RegionOp = null;
    var id: ?[]const u8 = null;
    errdefer if (id) |v| gpa.free(v);
    var kind: ?[]const u8 = null;
    errdefer if (kind) |v| gpa.free(v);
    var title: ?[]const u8 = null;
    errdefer if (title) |v| gpa.free(v);
    var status: ?RegionStatus = null;
    var ref_uri: ?[]const u8 = null;
    errdefer if (ref_uri) |v| gpa.free(v);

    var it = std.mem.splitScalar(u8, payload, ':');
    while (it.next()) |pair| {
        const eq = std.mem.indexOfScalar(u8, pair, '=').?;
        const k = pair[0..eq];
        const v = pair[eq + 1 ..];
        if (std.mem.eql(u8, k, "op")) {
            if (std.mem.eql(u8, v, "start")) {
                op = .start;
            } else if (std.mem.eql(u8, v, "end")) {
                op = .end;
            } else return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "id")) {
            if (v.len > 128 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (id) |old| gpa.free(old);
            id = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "kind")) {
            if (v.len > 64 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (kind) |old| gpa.free(old);
            kind = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "title")) {
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            if (title) |old| gpa.free(old);
            title = decoded;
        } else if (std.mem.eql(u8, k, "status")) {
            if (std.mem.eql(u8, v, "ok")) {
                status = .ok;
            } else if (std.mem.eql(u8, v, "err")) {
                status = .err;
            } else if (std.mem.eql(u8, v, "cancel")) {
                status = .cancel;
            } else return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "ref")) {
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            errdefer gpa.free(decoded);
            if (open_osc.hasDangerousUriScheme(decoded)) return error.InvalidFormat;
            if (ref_uri) |old| gpa.free(old);
            ref_uri = decoded;
        }
    }

    return .{
        .op = op orelse return error.InvalidFormat,
        .id = id orelse return error.InvalidFormat,
        .kind = kind orelse return error.InvalidFormat,
        .title = title,
        .status = status,
        .ref_uri = ref_uri,
    };
}

fn parsePrompt(gpa: std.mem.Allocator, payload: []const u8) ParseError!PromptEvent {
    var id: ?[]const u8 = null;
    errdefer if (id) |v| gpa.free(v);
    var clear = false;
    var input: PromptInput = .none;
    var placeholder: ?[]const u8 = null;
    errdefer if (placeholder) |v| gpa.free(v);
    var submit: ?[]const u8 = null;
    errdefer if (submit) |v| gpa.free(v);
    var items: std.ArrayList(PromptItem) = .empty;
    defer {
        for (items.items) |*item| item.deinit(gpa);
        items.deinit(gpa);
    }

    var it = std.mem.splitScalar(u8, payload, ':');
    while (it.next()) |pair| {
        const eq = std.mem.indexOfScalar(u8, pair, '=').?;
        const k = pair[0..eq];
        const v = pair[eq + 1 ..];
        if (std.mem.eql(u8, k, "id")) {
            if (v.len > 128 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (id) |old| gpa.free(old);
            id = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "clear")) {
            if (std.mem.eql(u8, v, "1")) {
                clear = true;
            } else if (std.mem.eql(u8, v, "0")) {
                clear = false;
            } else return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "input")) {
            if (std.mem.eql(u8, v, "none")) {
                input = .none;
            } else if (std.mem.eql(u8, v, "text")) {
                input = .text;
            } else if (std.mem.eql(u8, v, "number")) {
                input = .number;
            } else if (std.mem.eql(u8, v, "secret")) {
                input = .secret;
            } else return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "ph")) {
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            if (placeholder) |old| gpa.free(old);
            placeholder = decoded;
        } else if (std.mem.eql(u8, k, "submit")) {
            const decoded = try open_osc.decodeBase64UrlBytesLenient(gpa, v);
            errdefer gpa.free(decoded);
            if (decoded.len > MAX_PROMPT_SUBMIT_BYTES) return error.PayloadTooLarge;
            if (submit) |old| gpa.free(old);
            submit = decoded;
        } else if (std.mem.eql(u8, k, "items")) {
            var item_it = std.mem.splitScalar(u8, v, ',');
            while (item_it.next()) |raw_item| {
                if (items.items.len >= MAX_PROMPT_ITEMS) return error.TooManyItems;
                var parsed_item = try parsePromptItem(gpa, raw_item);
                errdefer parsed_item.deinit(gpa);
                try items.append(gpa, parsed_item);
            }
        }
    }

    const owned_id = id orelse return error.InvalidFormat;
    id = null;
    errdefer gpa.free(owned_id);

    const owned_submit = submit orelse try gpa.dupe(u8, "\r");
    submit = null;
    errdefer gpa.free(owned_submit);

    const owned_items = try items.toOwnedSlice(gpa);
    return .{
        .id = owned_id,
        .clear = clear,
        .input = input,
        .placeholder = placeholder,
        .submit = owned_submit,
        .items = owned_items,
    };
}

fn parsePromptItem(gpa: std.mem.Allocator, raw_item: []const u8) ParseError!PromptItem {
    var segs = std.mem.splitScalar(u8, raw_item, ';');
    const label_b64 = segs.next() orelse return error.InvalidFormat;
    const send_b64 = segs.next() orelse return error.InvalidFormat;
    if (label_b64.len == 0 or send_b64.len == 0) return error.InvalidFormat;

    const label = try open_osc.decodeBase64UrlUtf8Lenient(gpa, label_b64);
    errdefer gpa.free(label);
    const send_bytes = try open_osc.decodeBase64UrlBytesLenient(gpa, send_b64);
    errdefer gpa.free(send_bytes);
    if (send_bytes.len > MAX_PROMPT_SEND_BYTES) return error.PayloadTooLarge;

    var style: PromptItemStyle = .default;
    var mode: PromptItemMode = .send;
    if (segs.next()) |style_str| {
        if (std.mem.eql(u8, style_str, "default")) {
            style = .default;
        } else if (std.mem.eql(u8, style_str, "primary")) {
            style = .primary;
        } else if (std.mem.eql(u8, style_str, "danger")) {
            style = .danger;
        } else return error.InvalidFormat;
    }
    if (segs.next()) |mode_str| {
        if (std.mem.eql(u8, mode_str, "send")) {
            mode = .send;
        } else if (std.mem.eql(u8, mode_str, "prefill")) {
            mode = .prefill;
        } else return error.InvalidFormat;
    }
    if (segs.next() != null) return error.InvalidFormat;

    return .{
        .label = label,
        .send = send_bytes,
        .style = style,
        .mode = mode,
    };
}

fn parseActivity(gpa: std.mem.Allocator, payload: []const u8) ParseError!ActivityEvent {
    var state: ?open_osc.ProgramState = null;
    var kind: ?[]const u8 = null;
    errdefer if (kind) |v| gpa.free(v);
    var progress: ?u8 = null;
    var summary: ?[]const u8 = null;
    errdefer if (summary) |v| gpa.free(v);

    var it = std.mem.splitScalar(u8, payload, ':');
    while (it.next()) |pair| {
        const eq = std.mem.indexOfScalar(u8, pair, '=').?;
        const k = pair[0..eq];
        const v = pair[eq + 1 ..];
        if (std.mem.eql(u8, k, "state")) {
            if (std.mem.eql(u8, v, "idle")) {
                state = .idle;
            } else if (std.mem.eql(u8, v, "working")) {
                state = .working;
            } else if (std.mem.eql(u8, v, "blocked")) {
                state = .blocked;
            } else if (std.mem.eql(u8, v, "done")) {
                state = .done;
            } else if (std.mem.eql(u8, v, "error")) {
                state = .@"error";
            } else if (std.mem.eql(u8, v, "clear")) {
                state = .clear;
            } else return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "kind")) {
            if (v.len > 64 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (kind) |old| gpa.free(old);
            kind = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "progress")) {
            const p = std.fmt.parseInt(u8, v, 10) catch return error.InvalidFormat;
            if (p > 100) return error.InvalidFormat;
            progress = p;
        } else if (std.mem.eql(u8, k, "summary") or std.mem.eql(u8, k, "msg")) {
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            if (summary) |old| gpa.free(old);
            summary = decoded;
        }
    }

    return .{
        .state = state orelse return error.InvalidFormat,
        .kind = kind,
        .progress = progress,
        .summary = summary,
    };
}

fn parseResume(gpa: std.mem.Allocator, payload: []const u8) ParseError!ResumeEvent {
    var tool: ?[]const u8 = null;
    errdefer if (tool) |v| gpa.free(v);
    var resume_id: ?[]const u8 = null;
    errdefer if (resume_id) |v| gpa.free(v);

    var it = std.mem.splitScalar(u8, payload, ':');
    while (it.next()) |pair| {
        const eq = std.mem.indexOfScalar(u8, pair, '=').?;
        const k = pair[0..eq];
        const v = pair[eq + 1 ..];
        if (std.mem.eql(u8, k, "tool")) {
            if (v.len > 64 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (tool) |old| gpa.free(old);
            tool = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "resume_id") or std.mem.eql(u8, k, "id")) {
            if (v.len > 256 or open_osc.hasUnsafeControl(v) or !std.unicode.utf8ValidateSlice(v)) {
                return error.InvalidFormat;
            }
            if (resume_id) |old| gpa.free(old);
            resume_id = try gpa.dupe(u8, v);
        }
    }
    return .{
        .tool = tool orelse return error.InvalidFormat,
        .resume_id = resume_id orelse return error.InvalidFormat,
    };
}

fn parseTitle(gpa: std.mem.Allocator, payload: []const u8) ParseError!TitleEvent {
    var title: ?[]const u8 = null;
    errdefer if (title) |v| gpa.free(v);

    var it = std.mem.splitScalar(u8, payload, ':');
    while (it.next()) |pair| {
        const eq = std.mem.indexOfScalar(u8, pair, '=').?;
        const k = pair[0..eq];
        const v = pair[eq + 1 ..];
        if (std.mem.eql(u8, k, "title") or std.mem.eql(u8, k, "text")) {
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            if (title) |old| gpa.free(old);
            title = decoded;
        }
    }
    return .{ .title = title orelse return error.InvalidFormat };
}

/// Validates RFC-0001 §1.1 `key = ALPHA *15(ALPHA / DIGIT / "_")` (lowercase ASCII, 1..=16).
pub fn isValidLexicalKey(k: []const u8) bool {
    if (k.len == 0 or k.len > 16) return false;
    if (k[0] < 'a' or k[0] > 'z') return false;
    for (k[1..]) |ch| {
        const ok = (ch >= 'a' and ch <= 'z') or (ch >= '0' and ch <= '9') or ch == '_';
        if (!ok) return false;
    }
    return true;
}

/// Validates RFC-0001 §1.1 `value = 1*(VCHAR_NO_COLON)`.
pub fn isValidLexicalValue(v: []const u8) bool {
    if (v.len == 0) return false;
    for (v) |ch| {
        if (ch < 0x21 or ch > 0x7e or ch == ':') return false;
    }
    return true;
}

test "parse OSC 7900 matches RFC-0001 §5 reference test vectors and extended semantics" {
    const gpa = std.testing.allocator;

    // 1. badge vector
    var badge = try parse(gpa, "t=badge:k=model:v=b3B1cy00:scope=cmd");
    defer badge.deinit(gpa);
    try std.testing.expectEqualStrings("model", badge.badge.key.?);
    try std.testing.expectEqualStrings("opus-4", badge.badge.value.?);
    try std.testing.expectEqual(BadgeScope.cmd, badge.badge.scope);

    // 2. region vector
    var region = try parse(gpa, "t=region:op=end:id=d1:kind=diff:status=ok:ref=ZmlsZTovLy9zcmMvbWFpbi5ycw");
    defer region.deinit(gpa);
    try std.testing.expectEqual(RegionOp.end, region.region.op);
    try std.testing.expectEqualStrings("d1", region.region.id);
    try std.testing.expectEqualStrings("diff", region.region.kind);
    try std.testing.expectEqual(RegionStatus.ok, region.region.status.?);
    try std.testing.expectEqualStrings("file:///src/main.rs", region.region.ref_uri.?);

    // 3. prompt vector
    var prompt = try parse(
        gpa,
        "t=prompt:id=p1:input=text:ph=RW50ZXIgYnJhbmNoIG5hbWU:submit=DQ:items=QWxsb3c;MQ0;primary;send,RGVueQ;Mg0;danger;send",
    );
    defer prompt.deinit(gpa);
    try std.testing.expectEqualStrings("p1", prompt.prompt.id);
    try std.testing.expectEqual(PromptInput.text, prompt.prompt.input);
    try std.testing.expectEqualStrings("Enter branch name", prompt.prompt.placeholder.?);
    try std.testing.expectEqualStrings("\r", prompt.prompt.submit);
    try std.testing.expectEqual(@as(usize, 2), prompt.prompt.items.len);
    try std.testing.expectEqualStrings("Allow", prompt.prompt.items[0].label);
    try std.testing.expectEqualStrings("1\r", prompt.prompt.items[0].send);
    try std.testing.expectEqual(PromptItemStyle.primary, prompt.prompt.items[0].style);
    try std.testing.expectEqualStrings("Deny", prompt.prompt.items[1].label);
    try std.testing.expectEqualStrings("2\r", prompt.prompt.items[1].send);
    try std.testing.expectEqual(PromptItemStyle.danger, prompt.prompt.items[1].style);

    // 4. activity, resume, title
    var act = try parse(gpa, "t=activity:state=working:progress=42:summary=QnVpbGRpbmc");
    defer act.deinit(gpa);
    try std.testing.expectEqual(open_osc.ProgramState.working, act.activity.state);
    try std.testing.expectEqual(@as(?u8, 42), act.activity.progress);
    try std.testing.expectEqualStrings("Building", act.activity.summary.?);

    var res = try parse(gpa, "t=resume:tool=claude:resume_id=r_123");
    defer res.deinit(gpa);
    try std.testing.expectEqualStrings("claude", res.@"resume".tool);
    try std.testing.expectEqualStrings("r_123", res.@"resume".resume_id);

    var ttl = try parse(gpa, "t=title:title=VGVzdCBUaXRsZQ");
    defer ttl.deinit(gpa);
    try std.testing.expectEqualStrings("Test Title", ttl.title.title);

    // Forward-compat unknown keys ignored, unknown `t=` fails cleanly
    var compat = try parse(gpa, "t=badge:k=env:v=cHJvZA:future_field=xyz");
    defer compat.deinit(gpa);
    try std.testing.expectError(error.UnknownType, parse(gpa, "t=future_type:a=1"));
}
