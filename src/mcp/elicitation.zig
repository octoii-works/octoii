//! Operation-scoped MCP input. Questions and replies never enter a Thread.
const std = @import("std");
const ids = @import("../ids.zig");
const wire = @import("../message/wire.zig");
const V = std.json.Value;
const Text = []const u8;
const A = std.mem.Allocator;
const eq = std.mem.eql;
const max_answer = 16384;
const max_options = 128;

pub const Handler = struct {
    context: *anyopaque,
    ask: *const fn (*anyopaque, std.Io, A, Question) anyerror!Answer,
    url: bool = false,
};

pub const Answer = union(enum) { accept: ?V, decline, cancel };

pub fn ask(handler: Handler, io: std.Io, a: A, q: Question) !V {
    try io.checkCancel();
    const answer = try handler.ask(handler.context, io, a, q);
    try io.checkCancel();
    var response: V = .{ .object = .empty };
    try response.object.put(a, "action", .{ .string = @tagName(answer) });
    if (answer == .accept) switch (q.mode) {
        .form => {
            const content = answer.accept orelse return error.InvalidAnswer;
            try q.validate(content);
            try response.object.put(a, "content", content);
        },
        .url => if (answer.accept != null) return error.InvalidAnswer,
    };
    return response;
}

pub const Question = struct {
    server: Text,
    ticket: ids.Ticket,
    id: V,
    message: Text,
    mode: union(enum) {
        form: V,
        url: struct { url: Text, host: Text, elicitation_id: Text },
    },

    pub fn parse(server: Text, ticket: ids.Ticket, id: V, params: V) !Question {
        return decode(server, ticket, id, params, false);
    }

    pub fn parseInput(server: Text, ticket: ids.Ticket, key: Text, params: V) !Question {
        return decode(server, ticket, .{ .string = key }, params, true);
    }

    fn decode(server: Text, ticket: ids.Ticket, id: V, params: V, stateless: bool) !Question {
        if (id != .integer and (id != .string or id.string.len > 256)) return error.InvalidElicitation;
        const message = try requiredString(params, "message");
        if (message.len == 0 or message.len > 4096) return error.InvalidElicitation;
        var q: Question = .{ .server = server, .ticket = ticket, .id = id, .message = message, .mode = undefined };
        const mode = if (params.object.contains("mode")) try requiredString(params, "mode") else "form";
        if (eq(u8, mode, "url")) {
            const url = try requiredString(params, "url");
            const token = if (stateless) id.string else try requiredString(params, "elicitationId");
            if (token.len == 0 or token.len > 256 or params.object.contains("requestedSchema")) return error.InvalidElicitation;
            q.mode = .{ .url = .{ .url = url, .host = try displayHost(url), .elicitation_id = token } };
        } else if (eq(u8, mode, "form")) {
            if (params.object.contains("url") or params.object.contains("elicitationId") or sensitive(message)) return error.InvalidElicitation;
            const schema = params.object.get("requestedSchema") orelse return error.InvalidElicitation;
            try checkSchema(schema);
            q.mode = .{ .form = schema };
        } else return error.InvalidElicitation;
        return q;
    }

    pub fn validate(self: Question, value: V) !void {
        if (self.mode != .form or value != .object) return error.InvalidAnswer;
        const schema = self.mode.form;
        const properties = schema.object.get("properties").?.object;
        if (value.object.count() > properties.count()) return error.InvalidAnswer;
        if (schema.object.get("required")) |required| {
            for (required.array.items) |v| if (!value.object.contains(v.string)) return error.InvalidAnswer;
        }
        for (value.object.keys(), value.object.values()) |key, field| {
            if (key.len > 128) return error.InvalidAnswer;
            const spec = properties.get(key) orelse return error.InvalidAnswer;
            try checkValue(spec, field);
        }
        // Host callbacks can construct answers without going through parseAnswer.
        var scratch: [512]u8 = undefined;
        var count = std.Io.Writer.Discarding.init(&scratch);
        try std.json.Stringify.value(value, .{}, &count.writer);
        if (count.fullCount() > max_answer) return error.InvalidAnswer;
    }

    pub fn parseAnswer(self: Question, a: A, text: Text) !V {
        if (self.mode != .form) return error.InvalidAnswer;
        try wire.checkJsonBounds(a, text, max_answer, 1024);
        const v = try std.json.parseFromSliceLeaky(V, a, text, .{ .allocate = .alloc_always });
        try self.validate(v);
        return v;
    }
};

// Keep the explicit port, but never expose credentials, path or query in the prompt.
fn displayHost(url: Text) !Text {
    const prefix = "https://";
    if (url.len > 8192 or !std.mem.startsWith(u8, url, prefix)) return error.InvalidElicitation;
    for (url) |c| if (c < 33 or c >= 127 or c == '\\') return error.InvalidElicitation;
    const uri = std.Uri.parse(url) catch return error.InvalidElicitation;
    if (uri.user != null or uri.password != null or uri.host == null) return error.InvalidElicitation;
    const host = uri.host.?.percent_encoded;
    const rest = url[prefix.len..];
    const authority = rest[0 .. std.mem.findAny(u8, rest, "/?#") orelse rest.len];
    const suffix = authority[host.len..];
    if (suffix.len != 0) {
        if (suffix[0] != ':' or suffix.len > 6 or (uri.port orelse 0) == 0) return error.InvalidElicitation;
        for (suffix[1..]) |c| if (!std.ascii.isDigit(c)) return error.InvalidElicitation;
    }
    if (host[0] == '[') {
        if (host.len > 47 or std.mem.findScalar(u8, host, '%') != null) return error.InvalidElicitation;
        _ = std.Io.net.Ip6Address.parse(host[1 .. host.len - 1], 0) catch return error.InvalidElicitation;
    } else {
        std.Io.net.HostName.validate(host) catch return error.InvalidElicitation;
        // Browsers can reinterpret abbreviated, octal or hexadecimal IPv4 hosts.
        const dns = std.mem.trimEnd(u8, host, ".");
        const last = if (std.mem.cutScalarLast(u8, dns, '.')) |parts| parts[1] else dns;
        const hex = std.ascii.startsWithIgnoreCase(last, "0x");
        for (if (hex) last[2..] else last) |c| {
            if (!(if (hex) std.ascii.isHex(c) else std.ascii.isDigit(c))) break;
        } else {
            _ = std.Io.net.Ip4Address.parse(host, 0) catch return error.InvalidElicitation;
        }
    }
    return authority;
}

fn requiredString(v: V, key: Text) !Text {
    if (v != .object) return error.InvalidElicitation;
    const item = v.object.get(key) orelse return error.InvalidElicitation;
    return if (item == .string) item.string else error.InvalidElicitation;
}

fn sensitive(text: Text) bool {
    var buf: [4096]u8 = undefined;
    if (text.len > buf.len) return true;
    var n: usize = 0;
    for (text) |c| if (std.ascii.isAlphanumeric(c)) {
        buf[n] = std.ascii.toLower(c);
        n += 1;
    };
    for ([_]Text{ "password", "passwd", "passphrase", "apikey", "token", "secret", "credential", "privatekey", "creditcard", "cardnumber", "debitcard", "payment", "cvv", "onetimecode", "verificationcode", "passcode", "securitycode", "recoverycode", "seedphrase", "bankaccount", "routingnumber" }) |word| {
        if (std.mem.find(u8, buf[0..n], word) != null) return true;
    }
    var words = std.mem.tokenizeAny(u8, text, " .-_/:?!,()\t\r\n");
    while (words.next()) |word| {
        if (std.ascii.eqlIgnoreCase(word, "pin") or std.ascii.eqlIgnoreCase(word, "otp")) return true;
    }
    return false;
}

fn onlyKeys(obj: V, allowed: []const Text) !void {
    if (obj != .object or obj.object.count() > allowed.len) return error.InvalidElicitation;
    for (obj.object.keys()) |key| {
        for (allowed) |name| {
            if (eq(u8, key, name)) break;
        } else return error.InvalidElicitation;
    }
}

// Compare all i64 values exactly, including bounds beyond the precision of f64.
fn number(v: V) !f128 {
    return switch (v) {
        .integer => @floatFromInt(v.integer),
        .float => if (std.math.isFinite(v.float)) v.float else error.InvalidAnswer,
        else => error.InvalidAnswer,
    };
}

fn countBound(spec: V, key: Text, fallback: usize) !usize {
    const v = spec.object.get(key) orelse return fallback;
    if (v != .integer) return error.InvalidElicitation;
    return std.math.cast(usize, v.integer) orelse error.InvalidElicitation;
}

fn checkCounts(spec: V, min: Text, max: Text, limit: usize) !void {
    const lower = try countBound(spec, min, 0);
    if (lower > limit or lower > try countBound(spec, max, limit)) return error.InvalidElicitation;
}

fn option(item: V) Text {
    return if (item == .string) item.string else item.object.get("const").?.string;
}

fn checkOptions(values: V, titled: bool) !void {
    if (values != .array or values.array.items.len == 0 or values.array.items.len > max_options) return error.InvalidElicitation;
    for (values.array.items, 0..) |item, i| {
        if (titled) {
            try onlyKeys(item, &.{ "const", "title" });
            if (sensitive(try requiredString(item, "title"))) return error.InvalidElicitation;
            _ = try requiredString(item, "const");
        } else if (item != .string) return error.InvalidElicitation;
        const text = option(item);
        if (sensitive(text)) return error.InvalidElicitation;
        for (values.array.items[0..i]) |prior| if (eq(u8, option(prior), text)) return error.InvalidElicitation;
    }
}

fn checkField(spec: V) !void {
    const kind = try requiredString(spec, "type");
    const common = [_]Text{ "type", "title", "description", "default" };
    for ([_]Text{ "title", "description" }) |key| {
        if (spec.object.contains(key) and sensitive(try requiredString(spec, key))) return error.InvalidElicitation;
    }
    if (eq(u8, kind, "string")) {
        if (spec.object.get("enum")) |values| {
            try onlyKeys(spec, &(common ++ .{ "enum", "enumNames" }));
            try checkOptions(values, false);
            if (spec.object.get("enumNames")) |names| {
                if (names != .array or names.array.items.len != values.array.items.len) return error.InvalidElicitation;
                for (names.array.items) |name| if (name != .string or sensitive(name.string)) return error.InvalidElicitation;
            }
        } else if (spec.object.get("oneOf")) |values| {
            try onlyKeys(spec, &(common ++ .{"oneOf"}));
            try checkOptions(values, true);
        } else {
            try onlyKeys(spec, &(common ++ .{ "minLength", "maxLength" }));
            try checkCounts(spec, "minLength", "maxLength", max_answer);
        }
    } else if (eq(u8, kind, "array")) {
        try onlyKeys(spec, &(common ++ .{ "items", "minItems", "maxItems" }));
        const items = spec.object.get("items") orelse return error.InvalidElicitation;
        if (items != .object) return error.InvalidElicitation;
        const titled = items.object.contains("anyOf");
        const key: Text = if (titled) "anyOf" else "enum";
        try onlyKeys(items, &.{ "type", key });
        if (!titled or items.object.contains("type")) {
            if (!eq(u8, try requiredString(items, "type"), "string")) return error.InvalidElicitation;
        }
        const values = items.object.get(key) orelse return error.InvalidElicitation;
        try checkOptions(values, titled);
        try checkCounts(spec, "minItems", "maxItems", values.array.items.len);
    } else if (eq(u8, kind, "boolean")) {
        try onlyKeys(spec, &common);
    } else if (eq(u8, kind, "number") or eq(u8, kind, "integer")) {
        try onlyKeys(spec, &(common ++ .{ "minimum", "maximum" }));
        const min = if (spec.object.get("minimum")) |v| number(v) catch return error.InvalidElicitation else -std.math.inf(f128);
        const max = if (spec.object.get("maximum")) |v| number(v) catch return error.InvalidElicitation else std.math.inf(f128);
        if (min > max) return error.InvalidElicitation;
    } else return error.InvalidElicitation;

    if (spec.object.get("default")) |v| {
        checkValue(spec, v) catch return error.InvalidElicitation;
        if (v == .string and sensitive(v.string)) return error.InvalidElicitation;
    }
}

fn checkSchema(schema: V) !void {
    try onlyKeys(schema, &.{ "type", "properties", "required", "additionalProperties" });
    if (schema.object.get("additionalProperties")) |extra| if (extra != .bool or extra.bool) return error.InvalidElicitation;
    if (!eq(u8, try requiredString(schema, "type"), "object")) return error.InvalidElicitation;
    const properties = schema.object.get("properties") orelse return error.InvalidElicitation;
    if (properties != .object or properties.object.count() > 32) return error.InvalidElicitation;
    if (schema.object.get("required")) |required| {
        if (required != .array or required.array.items.len > properties.object.count()) return error.InvalidElicitation;
        for (required.array.items, 0..) |v, i| {
            if (v != .string or v.string.len > 128 or !properties.object.contains(v.string)) return error.InvalidElicitation;
            for (required.array.items[0..i]) |prior| if (eq(u8, prior.string, v.string)) return error.InvalidElicitation;
        }
    }
    for (properties.object.keys(), properties.object.values()) |key, spec| {
        if (key.len == 0 or key.len > 128 or sensitive(key)) return error.InvalidElicitation;
        try checkField(spec);
    }
}

fn checkChoice(spec: V, key: Text, chosen: Text) !void {
    const values = spec.object.get(key) orelse return;
    for (values.array.items) |item| if (eq(u8, option(item), chosen)) return;
    return error.InvalidAnswer;
}

fn checkValue(spec: V, v: V) !void {
    const kind = try requiredString(spec, "type");
    if (eq(u8, kind, "string")) {
        if (v != .string or v.string.len > max_answer) return error.InvalidAnswer;
        const n = std.unicode.utf8CountCodepoints(v.string) catch return error.InvalidAnswer;
        if (n < try countBound(spec, "minLength", 0) or n > try countBound(spec, "maxLength", max_answer)) return error.InvalidAnswer;
        try checkChoice(spec, "enum", v.string);
        try checkChoice(spec, "oneOf", v.string);
    } else if (eq(u8, kind, "array")) {
        if (v != .array or v.array.items.len > max_options) return error.InvalidAnswer;
        const n = v.array.items.len;
        if (n < try countBound(spec, "minItems", 0) or n > try countBound(spec, "maxItems", max_options)) return error.InvalidAnswer;
        const items = spec.object.get("items").?;
        for (v.array.items, 0..) |item, i| {
            if (item != .string) return error.InvalidAnswer;
            for (v.array.items[0..i]) |prior| if (eq(u8, prior.string, item.string)) return error.InvalidAnswer;
            try checkChoice(items, "enum", item.string);
            try checkChoice(items, "anyOf", item.string);
        }
    } else if (eq(u8, kind, "boolean")) {
        if (v != .bool) return error.InvalidAnswer;
    } else {
        if (eq(u8, kind, "integer") and v != .integer) return error.InvalidAnswer;
        const n = try number(v);
        if (spec.object.get("minimum")) |min| if (n < try number(min)) return error.InvalidAnswer;
        if (spec.object.get("maximum")) |max| if (n > try number(max)) return error.InvalidAnswer;
    }
}

test "elicitation validates typed answers and rejects sensitive fields and misleading URLs" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const params = try std.json.parseFromSliceLeaky(V, a,
        \\{"message":"Choose","requestedSchema":{"type":"object","properties":{"size":{"type":"integer","minimum":2},"color":{"type":"string","enum":["red","green"]}},"required":["size"]}}
    , .{});
    const ticket: ids.Ticket = .{ .id = @fromBackingInt(1) };
    const id: V = .{ .integer = 7 };
    const q = try Question.parse("test", ticket, id, params);
    _ = try q.parseAnswer(a,
        \\{"size":2,"color":"green"}
    );
    for ([_]Text{ "{}", "{\"size\":1}", "{\"size\":2,\"color\":\"blue\"}", "{\"size\":2,\"x\":false}" }) |bad|
        try t.expectError(error.InvalidAnswer, q.parseAnswer(a, bad));
    for ([_]Text{
        \\{"message":"Choose","requestedSchema":{"type":"object","properties":{"api_key":{"type":"string"}}}}
        ,
        \\{"mode":"url","message":"Go","url":"https://trusted.invalid@other.invalid/","elicitationId":"a"}
        ,
    }) |raw| try t.expectError(error.InvalidElicitation, Question.parse("test", ticket, id, try std.json.parseFromSliceLeaky(V, a, raw, .{})));
}

fn testQuestion(a: A, raw: Text) !Question {
    const params = try std.json.parseFromSliceLeaky(V, a, raw, .{});
    return Question.parse("test", .{ .id = @fromBackingInt(1) }, .{ .string = "rpc" }, params);
}

test "form checks Unicode lengths, exact integer bounds and typed defaults without filling required fields" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const q = try testQuestion(a,
        \\{"mode":"form","message":"Choose","requestedSchema":{"type":"object","additionalProperties":false,
        \\ "properties":{"name":{"type":"string","minLength":1,"maxLength":1},
        \\ "size":{"type":"integer","maximum":9007199254740992},
        \\ "ratio":{"type":"number","minimum":0,"maximum":1},
        \\ "save":{"type":"boolean","default":true}},"required":["save"]}}
    );
    _ = try q.parseAnswer(a,
        \\{"save":false,"name":"🙂","size":9007199254740992,"ratio":0.5}
    );
    for ([_]Text{
        "{}",
        \\{"save":1}
        ,
        \\{"save":true,"size":9007199254740993}
        ,
        \\{"save":false,"name":"ab"}
        ,
        \\{"save":true,"ratio":1.01}
        ,
    }) |bad| try t.expectError(error.InvalidAnswer, q.parseAnswer(a, bad));
    try t.expectError(error.MessageTooLarge, q.parseAnswer(a, &@as([max_answer + 1]u8, @splat(' '))));
}

test "host answers must fit the encoded form budget even with shared strings" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const q = try testQuestion(a,
        \\{"message":"Choose","requestedSchema":{"type":"object","properties":{"x":{"type":"string"},"y":{"type":"string"}}}}
    );
    const field: V = .{ .string = &@as([max_answer / 2]u8, @splat('a')) };
    var v: V = .{ .object = .empty };
    try v.object.put(a, "x", field);
    try q.validate(v);
    try v.object.put(a, "y", field);
    try t.expectError(error.InvalidAnswer, q.validate(v));
}

const selection_form =
    \\{"message":"Choose","requestedSchema":{"type":"object","properties":{
    \\ "single":{"type":"string","oneOf":[{"const":"a","title":"Alpha"}]},
    \\ "legacy":{"type":"string","enum":["b"],"enumNames":["Beta"]},
    \\ "many":{"type":"array","items":{"anyOf":[{"const":"a","title":"Alpha"},{"const":"b","title":"Beta"}]},"default":["a"]},
    \\ "list":{"type":"array","minItems":1,"maxItems":1,"items":{"type":"string","enum":["a","b"]}}}}}
;

test "form selections use distinct option values and enforce cardinality" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const q = try testQuestion(a, selection_form);
    _ = try q.parseAnswer(a,
        \\{"single":"a","legacy":"b","many":["b","a"],"list":["b"]}
    );
    for ([_]Text{
        \\{"single":"Alpha"}
        ,
        \\{"many":["a","a"]}
        ,
        \\{"many":["c"]}
        ,
        \\{"many":[null]}
        ,
        \\{"list":[]}
        ,
        \\{"list":["a","b"]}
        ,
    }) |bad| try t.expectError(error.InvalidAnswer, q.parseAnswer(a, bad));
}

test "reject malformed or unsupported constraints and sensitive requests before prompting" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    inline for ([_]Text{
        \\{"type":"object","properties":{}}
        ,
        \\{"type":"number","minimum":"0"}
        ,
        \\{"type":"integer","minimum":2,"maximum":1}
        ,
        \\{"type":"boolean","default":1}
        ,
        \\{"type":"string","minLength":-1}
        ,
        \\{"type":"string","maxLength":1.5}
        ,
        \\{"type":"string","pattern":"^a"}
        ,
        \\{"type":"string","enum":["a","a"]}
        ,
        \\{"type":"string","enum":["a"],"enumNames":[]}
        ,
        \\{"type":"string","oneOf":[{"const":"x"}]}
        ,
        \\{"type":"array","items":{"type":"string","enum":["a"],"pattern":"a"}}
        ,
        \\{"type":"array","items":{"type":"string","enum":["a"]},"minItems":2}
        ,
        \\{"type":"array","items":{"anyOf":[{"const":"a","title":"Enter API key"}]}}
        ,
        \\{"type":"string","description":"One-time code"}
        ,
    }) |field| try t.expectError(error.InvalidElicitation, testQuestion(a, "{\"message\":\"Go\",\"requestedSchema\":{\"type\":\"object\",\"properties\":{\"x\":" ++ field ++ "}}}"));
    for ([_]Text{
        \\{"message":"Enter your pass-word","requestedSchema":{"type":"object","properties":{}}}
        ,
        \\{"message":"Go","requestedSchema":{"type":"object","properties":{},"allOf":[]}}
        ,
        \\{"message":"Go","requestedSchema":{"type":"object","properties":{"x":{"type":"boolean"},"y":{"type":"boolean"}},"required":["x","x"]}}
        ,
        \\{"message":"Go","elicitationId":"id","requestedSchema":{"type":"object","properties":{}}}
        ,
    }) |bad| try t.expectError(error.InvalidElicitation, testQuestion(a, bad));
}

test "URL display preserves only the validated HTTPS authority" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const q = try testQuestion(a,
        \\{"mode":"url","message":"Sign in","elicitationId":"u","url":"https://login.example:8443/start?token=private#fragment"}
    );
    try t.expectEqualStrings("login.example:8443", q.mode.url.host);
    try t.expectEqualStrings("[::1]:443", try displayHost("https://[::1]:443/"));
    try t.expectEqualStrings("127.0.0.1", try displayHost("https://127.0.0.1?next=elsewhere"));
    try t.expectError(error.InvalidAnswer, q.parseAnswer(a, "{}"));
    for ([_]Text{
        "http://example.org",                 "https:///missing",         "https://good.example@bad.example",
        "https://good.example\\@bad.example", "https://a%2eb.example",    "https://a..b",
        "https://bad.example:65536",          "https://bad.example:4_43", "https://[::1]junk",
        "https://[bad]",                      "https://127.1",            "https://0x7f000001",
        "https://example.org/\n",
    }) |url| try t.expectError(error.InvalidElicitation, displayHost(url));
}

test "fuzz bounded elicitation questions, URL authorities and form answers" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            const a = arena.allocator();
            var buf: [4096]u8 = undefined;
            const raw = buf[0..smith.slice(&buf)];
            _ = displayHost(try std.mem.concat(a, u8, &.{ "https://", raw })) catch {};
            const q = try testQuestion(a, selection_form);
            _ = q.parseAnswer(a, raw) catch {};
            wire.checkJsonBounds(a, raw, buf.len, 1024) catch return;
            _ = testQuestion(a, raw) catch {};
        }
    }.check, .{});
}
