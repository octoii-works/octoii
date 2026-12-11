//! RFC-0000: Open standard OSC parsers & security validators
//! (`OSC 133/633`, `OSC 7`, `OSC 8`, `OSC 52`, `OSC 9;4`, `OSC 7501`, `OSC 7577`).

const std = @import("std");

pub const MAX_OSC7_URI_BYTES: usize = 4 * 1024;
pub const MAX_OSC8_URI_BYTES: usize = 4 * 1024;
pub const MAX_OSC8_PARAMS_BYTES: usize = 1024;
pub const MAX_OSC52_B64_BYTES: usize = 16 * 1024;
pub const MAX_OSC7501_FIELD_BYTES: usize = 4 * 1024;

pub const ParseError = error{
    InvalidFormat,
    InvalidUtf8,
    InvalidBase64,
    ForbiddenClipboardRead,
    ForbiddenUriScheme,
    Unauthorized,
    PayloadTooLarge,
    OutOfMemory,
};

/// `OSC 133` (and `OSC 633` lightweight alias) Semantic Shell Integration event.
pub const Osc133Phase = enum {
    prompt_start,
    command_start,
    command_executed,
    command_finished,
};

pub const Osc133 = struct {
    phase: Osc133Phase,
    exit_code: ?i32 = null,
    cmdline: ?[]const u8 = null,

    pub fn deinit(self: *Osc133, gpa: std.mem.Allocator) void {
        if (self.cmdline) |c| gpa.free(c);
        self.* = undefined;
    }
};

/// `OSC 7` current working directory update (`file://[host]/path`).
pub const Osc7 = struct {
    host: []const u8,
    path: []const u8,

    pub fn deinit(self: *Osc7, gpa: std.mem.Allocator) void {
        gpa.free(self.host);
        gpa.free(self.path);
        self.* = undefined;
    }
};

/// `OSC 8` hyperlink open (`uri != null`) or close (`uri == null`).
pub const Osc8 = struct {
    id: ?[]const u8 = null,
    params: []const u8,
    uri: ?[]const u8 = null,

    pub fn deinit(self: *Osc8, gpa: std.mem.Allocator) void {
        if (self.id) |id_val| gpa.free(id_val);
        if (self.params.len > 0) gpa.free(self.params);
        if (self.uri) |u| gpa.free(u);
        self.* = undefined;
    }
};

/// `OSC 52` clipboard write (read queries `?` are strictly rejected).
pub const Osc52 = struct {
    selection: []const u8,
    data: []const u8,
    is_clear: bool,

    pub fn deinit(self: *Osc52, gpa: std.mem.Allocator) void {
        if (self.selection.len > 0) gpa.free(self.selection);
        if (self.data.len > 0) gpa.free(self.data);
        self.* = undefined;
    }
};

/// `OSC 9;4` structured terminal progress bar state (`0..=4`).
pub const ProgressState = enum(u8) {
    remove = 0,
    normal = 1,
    @"error" = 2,
    indeterminate = 3,
    paused = 4,
};

pub const Osc9_4 = struct {
    state: ProgressState,
    progress: ?u8 = null,
};

/// `OSC 7501` Program Status Protocol event.
pub const ProgramState = enum {
    idle,
    working,
    blocked,
    done,
    @"error",
    clear,
};

pub const Osc7501 = struct {
    state: ProgramState,
    kind: ?[]const u8 = null,
    progress: ?u8 = null,
    app: ?[]const u8 = null,
    message: ?[]const u8 = null,
    id: ?[]const u8 = null,

    pub fn deinit(self: *Osc7501, gpa: std.mem.Allocator) void {
        if (self.kind) |v| gpa.free(v);
        if (self.app) |v| gpa.free(v);
        if (self.message) |v| gpa.free(v);
        if (self.id) |v| gpa.free(v);
        self.* = undefined;
    }
};

/// `OSC 7577` Signed Program Resume record.
pub const Osc7577 = struct {
    tool: []const u8,
    resume_id: []const u8,
    cwd: ?[]const u8 = null,
    authenticated: bool,

    pub fn deinit(self: *Osc7577, gpa: std.mem.Allocator) void {
        gpa.free(self.tool);
        gpa.free(self.resume_id);
        if (self.cwd) |c| gpa.free(c);
        self.* = undefined;
    }
};

/// Parses `OSC 133` / `OSC 633` payload (`A`, `B`, `C[;cmdline...]`, `D[;exit_code]`).
pub fn parseOsc133(gpa: std.mem.Allocator, payload: []const u8) ParseError!Osc133 {
    if (payload.len == 0) return error.InvalidFormat;

    var parts = std.mem.splitScalar(u8, payload, ';');
    const kind = parts.next() orelse return error.InvalidFormat;
    if (kind.len != 1) return error.InvalidFormat;

    switch (kind[0]) {
        'A' => return .{ .phase = .prompt_start },
        'B' => return .{ .phase = .command_start },
        'C' => {
            var cmdline_val: ?[]const u8 = null;
            if (parts.next()) |rest| {
                if (std.mem.startsWith(u8, rest, "cmdline_url=")) {
                    const raw = rest["cmdline_url=".len..];
                    const decoded = try percentDecodeUtf8(gpa, raw);
                    cmdline_val = decoded;
                } else if (std.mem.startsWith(u8, rest, "cmdline=")) {
                    const raw = rest["cmdline=".len..];
                    if (!std.unicode.utf8ValidateSlice(raw) or hasUnsafeControl(raw)) return error.InvalidFormat;
                    cmdline_val = try gpa.dupe(u8, raw);
                }
            }
            return .{ .phase = .command_executed, .cmdline = cmdline_val };
        },
        'D' => {
            var exit_code: ?i32 = null;
            if (parts.next()) |code_str| {
                if (code_str.len > 0) {
                    exit_code = std.fmt.parseInt(i32, code_str, 10) catch return error.InvalidFormat;
                }
            }
            return .{ .phase = .command_finished, .exit_code = exit_code };
        },
        else => return error.InvalidFormat,
    }
}

/// Parses and security-validates an `OSC 7` `file://[host]/path` URI.
pub fn parseOsc7(gpa: std.mem.Allocator, payload: []const u8) ParseError!Osc7 {
    if (payload.len == 0 or payload.len > MAX_OSC7_URI_BYTES) return error.PayloadTooLarge;
    if (!std.ascii.startsWithIgnoreCase(payload, "file://")) return error.ForbiddenUriScheme;

    const after_scheme = payload["file://".len..];
    const slash_idx = std.mem.indexOfScalar(u8, after_scheme, '/') orelse return error.InvalidFormat;
    const raw_host = after_scheme[0..slash_idx];
    const raw_path = after_scheme[slash_idx..];

    if (!std.unicode.utf8ValidateSlice(raw_host) or hasUnsafeControl(raw_host)) return error.InvalidFormat;

    const decoded_path = try percentDecodeUtf8(gpa, raw_path);
    errdefer gpa.free(decoded_path);
    if (decoded_path.len == 0 or decoded_path[0] != '/') return error.InvalidFormat;

    const host_copy = try gpa.dupe(u8, raw_host);
    return .{ .host = host_copy, .path = decoded_path };
}

/// Parses an `OSC 8` `<params>;<uri>` hyperlink sequence.
pub fn parseOsc8(gpa: std.mem.Allocator, payload: []const u8) ParseError!Osc8 {
    const sep_idx = std.mem.indexOfScalar(u8, payload, ';') orelse return error.InvalidFormat;
    const raw_params = payload[0..sep_idx];
    const raw_uri = payload[sep_idx + 1 ..];

    if (raw_params.len > MAX_OSC8_PARAMS_BYTES or raw_uri.len > MAX_OSC8_URI_BYTES) {
        return error.PayloadTooLarge;
    }
    if (!std.unicode.utf8ValidateSlice(raw_params) or hasUnsafeControl(raw_params)) return error.InvalidFormat;
    if (!std.unicode.utf8ValidateSlice(raw_uri) or hasUnsafeControl(raw_uri)) return error.InvalidFormat;

    var link_id: ?[]const u8 = null;
    if (raw_params.len > 0) {
        var kv_it = std.mem.splitScalar(u8, raw_params, ':');
        while (kv_it.next()) |kv| {
            if (std.mem.startsWith(u8, kv, "id=")) {
                const val = kv["id=".len..];
                if (val.len > 0 and link_id == null) {
                    link_id = try gpa.dupe(u8, val);
                }
            }
        }
    }
    errdefer if (link_id) |v| gpa.free(v);

    var uri_copy: ?[]const u8 = null;
    if (raw_uri.len > 0) {
        if (hasDangerousUriScheme(raw_uri)) return error.ForbiddenUriScheme;
        uri_copy = try gpa.dupe(u8, raw_uri);
    }
    errdefer if (uri_copy) |u| gpa.free(u);

    const params_copy = if (raw_params.len > 0) try gpa.dupe(u8, raw_params) else &[_]u8{};
    return .{
        .id = link_id,
        .params = params_copy,
        .uri = uri_copy,
    };
}

/// Parses `OSC 52` `<selection>;<base64_data>`, rejecting read queries (`?`).
pub fn parseOsc52(gpa: std.mem.Allocator, payload: []const u8) ParseError!Osc52 {
    const sep_idx = std.mem.indexOfScalar(u8, payload, ';') orelse return error.InvalidFormat;
    const selection = payload[0..sep_idx];
    const data_b64 = payload[sep_idx + 1 ..];

    if (selection.len > 32) return error.PayloadTooLarge;
    for (selection) |ch| {
        if (!std.ascii.isAlphabetic(ch)) return error.InvalidFormat;
    }
    if (std.mem.eql(u8, data_b64, "?")) {
        return error.ForbiddenClipboardRead;
    }
    if (data_b64.len > MAX_OSC52_B64_BYTES) return error.PayloadTooLarge;

    if (data_b64.len == 0) {
        const sel_copy = if (selection.len > 0) try gpa.dupe(u8, selection) else &[_]u8{};
        return .{ .selection = sel_copy, .data = &.{}, .is_clear = true };
    }

    const decoded_len = std.base64.standard.Decoder.calcSizeForSlice(data_b64) catch return error.InvalidBase64;
    const decoded = try gpa.alloc(u8, decoded_len);
    errdefer gpa.free(decoded);
    std.base64.standard.Decoder.decode(decoded, data_b64) catch return error.InvalidBase64;
    if (!std.unicode.utf8ValidateSlice(decoded)) return error.InvalidUtf8;

    const sel_copy = if (selection.len > 0) try gpa.dupe(u8, selection) else &[_]u8{};
    return .{
        .selection = sel_copy,
        .data = decoded,
        .is_clear = false,
    };
}

/// Parses `OSC 9;4;<state>[;<progress>]` payload after `9;` prefix (i.e. `4;<state>[;<progress>]`).
pub fn parseOsc9_4(payload: []const u8) ParseError!Osc9_4 {
    if (!std.mem.startsWith(u8, payload, "4;")) return error.InvalidFormat;
    const rest = payload[2..];
    var it = std.mem.splitScalar(u8, rest, ';');
    const state_str = it.next() orelse return error.InvalidFormat;
    const state_num = std.fmt.parseInt(u8, state_str, 10) catch return error.InvalidFormat;
    if (state_num > 4) return error.InvalidFormat;
    const state: ProgressState = @fromBackingInt(state_num);

    var progress: ?u8 = null;
    if (it.next()) |prog_str| {
        if (prog_str.len > 0) {
            const p = std.fmt.parseInt(u8, prog_str, 10) catch return error.InvalidFormat;
            if (p > 100) return error.InvalidFormat;
            progress = p;
        }
    }
    if (it.next() != null) return error.InvalidFormat;
    return .{ .state = state, .progress = progress };
}

/// Parses `OSC 7501` key=value status update (colon-delimited `key=val`).
pub fn parseOsc7501(gpa: std.mem.Allocator, payload: []const u8) ParseError!Osc7501 {
    if (payload.len == 0 or payload.len > MAX_OSC7501_FIELD_BYTES) return error.PayloadTooLarge;

    var state: ?ProgramState = null;
    var kind: ?[]const u8 = null;
    errdefer if (kind) |v| gpa.free(v);
    var progress: ?u8 = null;
    var app: ?[]const u8 = null;
    errdefer if (app) |v| gpa.free(v);
    var message: ?[]const u8 = null;
    errdefer if (message) |v| gpa.free(v);
    var id: ?[]const u8 = null;
    errdefer if (id) |v| gpa.free(v);

    var pairs = std.mem.splitScalar(u8, payload, ':');
    while (pairs.next()) |pair| {
        if (pair.len == 0) continue;
        const eq_idx = std.mem.indexOfScalar(u8, pair, '=') orelse return error.InvalidFormat;
        const k = pair[0..eq_idx];
        const v = pair[eq_idx + 1 ..];

        if (std.mem.eql(u8, k, "state")) {
            state = parseProgramState(v) orelse return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "kind")) {
            if (v.len == 0 or v.len > 64 or !isAsciiIdent(v)) return error.InvalidFormat;
            if (kind) |old| gpa.free(old);
            kind = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "progress")) {
            const p = std.fmt.parseInt(u8, v, 10) catch return error.InvalidFormat;
            if (p > 100) return error.InvalidFormat;
            progress = p;
        } else if (std.mem.eql(u8, k, "app")) {
            if (v.len == 0 or v.len > 64 or hasUnsafeControl(v) or !std.unicode.utf8ValidateSlice(v)) {
                return error.InvalidFormat;
            }
            if (app) |old| gpa.free(old);
            app = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "msg")) {
            const decoded = try decodeBase64UrlUtf8Lenient(gpa, v);
            if (message) |old| gpa.free(old);
            message = decoded;
        } else if (std.mem.eql(u8, k, "id")) {
            if (v.len == 0 or v.len > 128 or hasUnsafeControl(v) or !std.unicode.utf8ValidateSlice(v)) {
                return error.InvalidFormat;
            }
            if (id) |old| gpa.free(old);
            id = try gpa.dupe(u8, v);
        }
    }

    return .{
        .state = state orelse return error.InvalidFormat,
        .kind = kind,
        .progress = progress,
        .app = app,
        .message = message,
        .id = id,
    };
}

pub const OSC7577_DOMAIN = "osc7577-v1\x00";

/// Parses `OSC 7577` resume anchor (`tool=...:id=...[:cwd=<b64url>]:mac=<64hex>` or `:t=<64hex>`).
/// When `expected_token` is provided, requires constant-time HMAC-SHA256 verification.
pub fn parseOsc7577(
    gpa: std.mem.Allocator,
    payload: []const u8,
    expected_token: ?[]const u8,
) ParseError!Osc7577 {
    if (payload.len == 0 or payload.len > MAX_OSC7501_FIELD_BYTES) return error.PayloadTooLarge;

    const split = splitTrailingAuth(payload);
    var authenticated = false;

    if (expected_token) |tok| {
        const auth = split.mac_hex orelse return error.Unauthorized;
        try verifyHmacHex(OSC7577_DOMAIN, tok, split.body, auth);
        authenticated = true;
    } else if (split.mac_hex != null) {
        return error.Unauthorized;
    }

    var tool: ?[]const u8 = null;
    errdefer if (tool) |v| gpa.free(v);
    var resume_id: ?[]const u8 = null;
    errdefer if (resume_id) |v| gpa.free(v);
    var cwd: ?[]const u8 = null;
    errdefer if (cwd) |v| gpa.free(v);

    var pairs = std.mem.splitScalar(u8, split.body, ':');
    while (pairs.next()) |pair| {
        if (pair.len == 0) continue;
        const eq_idx = std.mem.indexOfScalar(u8, pair, '=') orelse return error.InvalidFormat;
        const k = pair[0..eq_idx];
        const v = pair[eq_idx + 1 ..];

        if (std.mem.eql(u8, k, "v")) {
            if (!std.mem.eql(u8, v, "1")) return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "tool")) {
            if (v.len == 0 or v.len > 64 or !isAsciiIdent(v)) return error.InvalidFormat;
            if (tool) |old| gpa.free(old);
            tool = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "id") or std.mem.eql(u8, k, "resume_id")) {
            if (v.len == 0 or v.len > 256 or hasUnsafeControl(v) or !std.unicode.utf8ValidateSlice(v)) {
                return error.InvalidFormat;
            }
            if (resume_id) |old| gpa.free(old);
            resume_id = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "cwd")) {
            const decoded = try decodeBase64UrlUtf8Lenient(gpa, v);
            if (cwd) |old| gpa.free(old);
            cwd = decoded;
        }
    }

    return .{
        .tool = tool orelse return error.InvalidFormat,
        .resume_id = resume_id orelse return error.InvalidFormat,
        .cwd = cwd,
        .authenticated = authenticated,
    };
}

// -----------------------------------------------------------------------------
// Shared RFC-0001 / HMAC / URI / Base64url helpers
// -----------------------------------------------------------------------------

pub const TrailingAuthSplit = struct {
    body: []const u8,
    mac_hex: ?[]const u8,
};

/// Splits trailing `:mac=<hex>` or `:t=<hex>` (or standalone `mac=`/`t=`) cleanly.
pub fn splitTrailingAuth(payload: []const u8) TrailingAuthSplit {
    if (std.mem.lastIndexOf(u8, payload, ":mac=")) |idx| {
        return .{ .body = payload[0..idx], .mac_hex = payload[idx + ":mac=".len ..] };
    }
    if (std.mem.lastIndexOf(u8, payload, ":t=")) |idx| {
        return .{ .body = payload[0..idx], .mac_hex = payload[idx + ":t=".len ..] };
    }
    return .{ .body = payload, .mac_hex = null };
}

pub fn verifyHmacHex(
    domain: []const u8,
    token: []const u8,
    body: []const u8,
    provided_hex: []const u8,
) ParseError!void {
    if (token.len == 0 or provided_hex.len != 64) return error.Unauthorized;
    for (provided_hex) |ch| {
        const is_lower_hex = (ch >= '0' and ch <= '9') or (ch >= 'a' and ch <= 'f');
        if (!is_lower_hex) return error.Unauthorized;
    }
    var provided_mac: [32]u8 = undefined;
    _ = std.fmt.hexToBytes(&provided_mac, provided_hex) catch return error.Unauthorized;

    var expected_mac: [32]u8 = undefined;
    var hmac = std.crypto.auth.hmac.sha2.HmacSha256.init(token);
    hmac.update(domain);
    hmac.update(body);
    hmac.final(&expected_mac);

    if (!std.crypto.timing_safe.eql([32]u8, expected_mac, provided_mac)) {
        return error.Unauthorized;
    }
}

pub fn computeHmacHex(domain: []const u8, token: []const u8, body: []const u8) [64]u8 {
    var mac: [32]u8 = undefined;
    var hmac = std.crypto.auth.hmac.sha2.HmacSha256.init(token);
    hmac.update(domain);
    hmac.update(body);
    hmac.final(&mac);
    return std.fmt.bytesToHex(mac, .lower);
}

pub const Base64Error = error{
    InvalidFormat,
    InvalidUtf8,
    InvalidBase64,
    OutOfMemory,
};

/// Decodes unpadded (or tolerantly `=`-padded) Base64url bytes into a newly allocated buffer.
pub fn decodeBase64UrlBytesLenient(gpa: std.mem.Allocator, encoded: []const u8) Base64Error![]u8 {
    if (encoded.len == 0) return try gpa.alloc(u8, 0);

    var stripped = encoded;
    var pad_count: usize = 0;
    while (stripped.len > 0 and stripped[stripped.len - 1] == '=') {
        stripped = stripped[0 .. stripped.len - 1];
        pad_count += 1;
        if (pad_count > 2) return error.InvalidBase64;
    }
    if (pad_count > 0 and encoded.len % 4 != 0) return error.InvalidBase64;
    if (stripped.len == 0) return error.InvalidBase64;

    const out_len = std.base64.url_safe_no_pad.Decoder.calcSizeForSlice(stripped) catch return error.InvalidBase64;
    const out = try gpa.alloc(u8, out_len);
    errdefer gpa.free(out);
    std.base64.url_safe_no_pad.Decoder.decode(out, stripped) catch return error.InvalidBase64;
    return out;
}

/// Decodes unpadded (or tolerantly `=`-padded) Base64url UTF-8 text and rejects unsafe C0/DEL/C1 controls.
pub fn decodeBase64UrlUtf8Lenient(gpa: std.mem.Allocator, encoded: []const u8) Base64Error![]u8 {
    const out = try decodeBase64UrlBytesLenient(gpa, encoded);
    errdefer gpa.free(out);
    if (!std.unicode.utf8ValidateSlice(out)) return error.InvalidUtf8;
    if (hasUnsafeControl(out)) return error.InvalidFormat;
    return out;
}

pub fn hasUnsafeControl(bytes: []const u8) bool {
    for (bytes) |b| {
        if (b == 0x7f) return true;
        if (b < 0x20 and b != '\n' and b != '\r' and b != '\t') return true;
    }
    return false;
}

pub fn isAsciiIdent(s: []const u8) bool {
    if (s.len == 0) return false;
    for (s) |ch| {
        const ok = std.ascii.isAlphanumeric(ch) or ch == '_' or ch == '-' or ch == '.';
        if (!ok) return false;
    }
    return true;
}

pub fn hasDangerousUriScheme(uri: []const u8) bool {
    const lower_prefixes = [_][]const u8{ "javascript:", "vbscript:", "data:" };
    for (lower_prefixes) |prefix| {
        if (uri.len >= prefix.len and std.ascii.eqlIgnoreCase(uri[0..prefix.len], prefix)) {
            return true;
        }
    }
    return false;
}

fn parseProgramState(s: []const u8) ?ProgramState {
    if (std.mem.eql(u8, s, "idle")) return .idle;
    if (std.mem.eql(u8, s, "working")) return .working;
    if (std.mem.eql(u8, s, "blocked")) return .blocked;
    if (std.mem.eql(u8, s, "done")) return .done;
    if (std.mem.eql(u8, s, "error")) return .@"error";
    if (std.mem.eql(u8, s, "clear")) return .clear;
    return null;
}

fn percentDecodeUtf8(gpa: std.mem.Allocator, raw: []const u8) ParseError![]u8 {
    var out: std.ArrayList(u8) = .empty;
    errdefer out.deinit(gpa);

    var i: usize = 0;
    while (i < raw.len) {
        if (raw[i] == '%') {
            if (i + 2 >= raw.len) return error.InvalidFormat;
            const hi = std.fmt.charToDigit(raw[i + 1], 16) catch return error.InvalidFormat;
            const lo = std.fmt.charToDigit(raw[i + 2], 16) catch return error.InvalidFormat;
            const b: u8 = (hi << 4) | lo;
            if (b == 0 or b == 0x7f or (b < 0x20 and b != '\n' and b != '\r' and b != '\t')) {
                return error.InvalidFormat;
            }
            try out.append(gpa, b);
            i += 3;
        } else {
            const b = raw[i];
            if (b == 0 or b == 0x7f or (b < 0x20 and b != '\n' and b != '\r' and b != '\t')) {
                return error.InvalidFormat;
            }
            try out.append(gpa, b);
            i += 1;
        }
    }
    const owned = try out.toOwnedSlice(gpa);
    errdefer gpa.free(owned);
    if (!std.unicode.utf8ValidateSlice(owned)) return error.InvalidUtf8;
    return owned;
}

test "open_osc parses OSC 133, 7, 8, 52, 9;4, 7501 and enforces security checks" {
    const gpa = std.testing.allocator;

    // OSC 133 A/B/C/D
    var a = try parseOsc133(gpa, "A");
    defer a.deinit(gpa);
    try std.testing.expectEqual(Osc133Phase.prompt_start, a.phase);

    var c = try parseOsc133(gpa, "C;cmdline_url=git%20status");
    defer c.deinit(gpa);
    try std.testing.expectEqual(Osc133Phase.command_executed, c.phase);
    try std.testing.expectEqualStrings("git status", c.cmdline.?);

    var d = try parseOsc133(gpa, "D;42");
    defer d.deinit(gpa);
    try std.testing.expectEqual(Osc133Phase.command_finished, d.phase);
    try std.testing.expectEqual(@as(?i32, 42), d.exit_code);

    // OSC 7
    var cwd = try parseOsc7(gpa, "file://macbook.local/Users/dev/my%20repo");
    defer cwd.deinit(gpa);
    try std.testing.expectEqualStrings("macbook.local", cwd.host);
    try std.testing.expectEqualStrings("/Users/dev/my repo", cwd.path);
    try std.testing.expectError(error.ForbiddenUriScheme, parseOsc7(gpa, "http://example.com/a"));
    try std.testing.expectError(error.InvalidFormat, parseOsc7(gpa, "file://host/bad%00path"));

    // OSC 8 open & close & reject javascript:
    var link = try parseOsc8(gpa, "id=blk1;https://octoii.dev/docs");
    defer link.deinit(gpa);
    try std.testing.expectEqualStrings("blk1", link.id.?);
    try std.testing.expectEqualStrings("https://octoii.dev/docs", link.uri.?);

    var close_link = try parseOsc8(gpa, ";");
    defer close_link.deinit(gpa);
    try std.testing.expectEqual(@as(?[]const u8, null), close_link.uri);
    try std.testing.expectError(error.ForbiddenUriScheme, parseOsc8(gpa, ";javascript:alert(1)"));

    // OSC 52 write ok, read (?) forbidden
    var clip = try parseOsc52(gpa, "c;aGVsbG8=");
    defer clip.deinit(gpa);
    try std.testing.expectEqualStrings("c", clip.selection);
    try std.testing.expectEqualStrings("hello", clip.data);
    try std.testing.expectError(error.ForbiddenClipboardRead, parseOsc52(gpa, "c;?"));

    // OSC 9;4 progress
    const p = try parseOsc9_4("4;1;75");
    try std.testing.expectEqual(ProgressState.normal, p.state);
    try std.testing.expectEqual(@as(?u8, 75), p.progress);
    try std.testing.expectError(error.InvalidFormat, parseOsc9_4("4;5;50"));
    try std.testing.expectError(error.InvalidFormat, parseOsc9_4("4;1;101"));

    // OSC 7501
    var st = try parseOsc7501(gpa, "state=blocked:kind=permission:progress=50:msg=SGVsbG8");
    defer st.deinit(gpa);
    try std.testing.expectEqual(ProgramState.blocked, st.state);
    try std.testing.expectEqualStrings("permission", st.kind.?);
    try std.testing.expectEqual(@as(?u8, 50), st.progress);
    try std.testing.expectEqualStrings("Hello", st.message.?);
}

test "parseOsc7577 verifies constant-time HMAC-SHA256 token and rejects forgery" {
    const gpa = std.testing.allocator;
    const token = "0123456789abcdef0123456789abcdef";
    const body = "v=1:tool=octoii-agent:id=sess_42:cwd=L3dvcmtzcGFjZQ";
    const mac = computeHmacHex(OSC7577_DOMAIN, token, body);
    const payload = try std.fmt.allocPrint(gpa, "{s}:mac={s}", .{ body, mac });
    defer gpa.free(payload);

    var ok = try parseOsc7577(gpa, payload, token);
    defer ok.deinit(gpa);
    try std.testing.expect(ok.authenticated);
    try std.testing.expectEqualStrings("octoii-agent", ok.tool);
    try std.testing.expectEqualStrings("sess_42", ok.resume_id);
    try std.testing.expectEqualStrings("/workspace", ok.cwd.?);

    // Forged MAC or missing MAC rejected when token configured
    var forged = try gpa.dupe(u8, payload);
    defer gpa.free(forged);
    forged[forged.len - 1] = if (forged[forged.len - 1] == '0') '1' else '0';
    try std.testing.expectError(error.Unauthorized, parseOsc7577(gpa, forged, token));
    try std.testing.expectError(error.Unauthorized, parseOsc7577(gpa, body, token));

    // Unauthenticated probe allowed only when token is null and no mac attached
    var unauth = try parseOsc7577(gpa, body, null);
    defer unauth.deinit(gpa);
    try std.testing.expect(!unauth.authenticated);
}
