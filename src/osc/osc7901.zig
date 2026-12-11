//! RFC-0001 §3: `OSC 7901` Signed Program Message Protocol parser & constant-time HMAC-SHA256 gate.

const std = @import("std");
const open_osc = @import("open_osc.zig");
const osc7900 = @import("osc7900.zig");

pub const OSC7901_DOMAIN = "osc7901-v1\x00";
pub const MAX_OSC7901_PAYLOAD_BYTES: usize = 16 * 1024;
pub const MAX_OSC7901_REFS: usize = 8;

pub const ParseError = error{
    InvalidFormat,
    InvalidUtf8,
    InvalidBase64,
    Unauthorized,
    PayloadTooLarge,
    TooManyRefs,
    OutOfMemory,
};

pub const Osc7901Op = enum {
    upsert,
    delete,
    patch,
    done,
    cancel,
    @"error",

    pub fn fromStr(s: []const u8) ?Osc7901Op {
        if (std.mem.eql(u8, s, "upsert")) return .upsert;
        if (std.mem.eql(u8, s, "delete")) return .delete;
        if (std.mem.eql(u8, s, "patch")) return .patch;
        if (std.mem.eql(u8, s, "done")) return .done;
        if (std.mem.eql(u8, s, "cancel")) return .cancel;
        if (std.mem.eql(u8, s, "error")) return .@"error";
        return null;
    }
};

pub const Osc7901Ref = struct {
    uri: []const u8,
    mime: ?[]const u8 = null,

    pub fn deinit(self: *Osc7901Ref, gpa: std.mem.Allocator) void {
        gpa.free(self.uri);
        if (self.mime) |m| gpa.free(m);
        self.* = undefined;
    }
};

pub const Osc7901Message = struct {
    id: []const u8,
    op: Osc7901Op = .upsert,
    to: ?[]const u8 = null,
    body: ?[]const u8 = null,
    body_ref: ?[]const u8 = null,
    refs: []Osc7901Ref = &.{},
    authenticated: bool,

    pub fn deinit(self: *Osc7901Message, gpa: std.mem.Allocator) void {
        gpa.free(self.id);
        if (self.to) |v| gpa.free(v);
        if (self.body) |v| gpa.free(v);
        if (self.body_ref) |v| gpa.free(v);
        if (self.refs.len > 0) {
            for (self.refs) |*r| r.deinit(gpa);
            gpa.free(self.refs);
        }
        self.* = undefined;
    }
};

/// Parses and verifies an `OSC 7901` frame using constant-time HMAC-SHA256 (`OSC7901_TOKEN`).
/// Rejects missing, malformed, or forged authentication tags with `error.Unauthorized`.
pub fn parseAndVerify(
    gpa: std.mem.Allocator,
    payload: []const u8,
    token: []const u8,
) ParseError!Osc7901Message {
    if (payload.len == 0 or payload.len > MAX_OSC7901_PAYLOAD_BYTES) return error.PayloadTooLarge;
    if (token.len == 0) return error.Unauthorized;

    const split = open_osc.splitTrailingAuth(payload);
    const mac_hex = split.mac_hex orelse return error.Unauthorized;
    open_osc.verifyHmacHex(OSC7901_DOMAIN, token, split.body, mac_hex) catch return error.Unauthorized;

    var id: ?[]const u8 = null;
    errdefer if (id) |v| gpa.free(v);
    var op: Osc7901Op = .upsert;
    var to: ?[]const u8 = null;
    errdefer if (to) |v| gpa.free(v);
    var body: ?[]const u8 = null;
    errdefer if (body) |v| gpa.free(v);
    var body_ref: ?[]const u8 = null;
    errdefer if (body_ref) |v| gpa.free(v);
    var refs: std.ArrayList(Osc7901Ref) = .empty;
    defer {
        for (refs.items) |*r| r.deinit(gpa);
        refs.deinit(gpa);
    }

    var pairs = std.mem.splitScalar(u8, split.body, ':');
    while (pairs.next()) |pair| {
        const eq = std.mem.indexOfScalar(u8, pair, '=') orelse return error.InvalidFormat;
        const k = pair[0..eq];
        const v = pair[eq + 1 ..];
        if (!osc7900.isValidLexicalKey(k) or !osc7900.isValidLexicalValue(v)) return error.InvalidFormat;

        if (std.mem.eql(u8, k, "v")) {
            if (!std.mem.eql(u8, v, "1")) return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "id")) {
            if (v.len > 128 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (id) |old| gpa.free(old);
            id = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "op")) {
            op = Osc7901Op.fromStr(v) orelse return error.InvalidFormat;
        } else if (std.mem.eql(u8, k, "to")) {
            if (v.len > 128 or !open_osc.isAsciiIdent(v)) return error.InvalidFormat;
            if (to) |old| gpa.free(old);
            to = try gpa.dupe(u8, v);
        } else if (std.mem.eql(u8, k, "body")) {
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            if (body) |old| gpa.free(old);
            body = decoded;
        } else if (std.mem.eql(u8, k, "body_ref")) {
            const decoded = try open_osc.decodeBase64UrlUtf8Lenient(gpa, v);
            errdefer gpa.free(decoded);
            if (open_osc.hasDangerousUriScheme(decoded)) return error.InvalidFormat;
            if (body_ref) |old| gpa.free(old);
            body_ref = decoded;
        } else if (std.mem.eql(u8, k, "refs")) {
            var item_it = std.mem.splitScalar(u8, v, ',');
            while (item_it.next()) |item| {
                if (refs.items.len >= MAX_OSC7901_REFS) return error.TooManyRefs;
                var ref = try parseRefItem(gpa, item);
                errdefer ref.deinit(gpa);
                try refs.append(gpa, ref);
            }
        }
    }

    const owned_id = id orelse return error.InvalidFormat;
    id = null;
    errdefer gpa.free(owned_id);

    return .{
        .id = owned_id,
        .op = op,
        .to = to,
        .body = body,
        .body_ref = body_ref,
        .refs = try refs.toOwnedSlice(gpa),
        .authenticated = true,
    };
}

fn parseRefItem(gpa: std.mem.Allocator, raw: []const u8) ParseError!Osc7901Ref {
    if (raw.len == 0) return error.InvalidFormat;
    if (std.mem.indexOfScalar(u8, raw, ';')) |sep| {
        const uri_b64 = raw[0..sep];
        const mime = raw[sep + 1 ..];
        if (uri_b64.len == 0 or mime.len == 0 or mime.len > 128) return error.InvalidFormat;
        if (open_osc.hasUnsafeControl(mime) or !std.unicode.utf8ValidateSlice(mime)) return error.InvalidFormat;
        const uri = try open_osc.decodeBase64UrlUtf8Lenient(gpa, uri_b64);
        errdefer gpa.free(uri);
        if (open_osc.hasDangerousUriScheme(uri)) return error.InvalidFormat;
        return .{ .uri = uri, .mime = try gpa.dupe(u8, mime) };
    } else {
        const uri = try open_osc.decodeBase64UrlUtf8Lenient(gpa, raw);
        errdefer gpa.free(uri);
        if (open_osc.hasDangerousUriScheme(uri)) return error.InvalidFormat;
        return .{ .uri = uri, .mime = null };
    }
}

test "OSC 7901 verifies RFC-0001 §5 golden test vector and rejects forged/unauthenticated payloads" {
    const gpa = std.testing.allocator;
    const token = "0123456789abcdef0123456789abcdef";
    const vector =
        "id=m1:to=in_42:body=SGVsbG8gZnJvbSBhZ2VudA:refs=ZmlsZTovLy90bXAvY2hhcnQucG5n;image/png:mac=7efda37a4deecebba3750f3009c75ccea59ea8a336722d3b983bebe15a67d307";

    var msg = try parseAndVerify(gpa, vector, token);
    defer msg.deinit(gpa);

    try std.testing.expect(msg.authenticated);
    try std.testing.expectEqual(Osc7901Op.upsert, msg.op);
    try std.testing.expectEqualStrings("m1", msg.id);
    try std.testing.expectEqualStrings("in_42", msg.to.?);
    try std.testing.expectEqualStrings("Hello from agent", msg.body.?);
    try std.testing.expectEqual(@as(usize, 1), msg.refs.len);
    try std.testing.expectEqualStrings("file:///tmp/chart.png", msg.refs[0].uri);
    try std.testing.expectEqualStrings("image/png", msg.refs[0].mime.?);

    // Forged MAC or tampered body rejected
    try std.testing.expectError(error.Unauthorized, parseAndVerify(gpa, vector, "wrong-token"));
    try std.testing.expectError(error.Unauthorized, parseAndVerify(gpa, "id=m1:body=SGk", token));

    // Also verify `t=` auth tag & `op=patch|done|cancel|error`
    const patch_body = "v=1:op=patch:id=m1:body=dXBkYXRl";
    const patch_mac = open_osc.computeHmacHex(OSC7901_DOMAIN, token, patch_body);
    const patch_payload = try std.fmt.allocPrint(gpa, "{s}:t={s}", .{ patch_body, patch_mac });
    defer gpa.free(patch_payload);

    var patched = try parseAndVerify(gpa, patch_payload, token);
    defer patched.deinit(gpa);
    try std.testing.expectEqual(Osc7901Op.patch, patched.op);
    try std.testing.expectEqualStrings("update", patched.body.?);
}
