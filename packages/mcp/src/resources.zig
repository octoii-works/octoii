//! Resource URIs and cursors are opaque to the host. Only the selected
//! server interprets them. Resource helpers share the ordinary script ABI.
const std = @import("std");
const core = @import("octoii_core");
const tools = core.tools;
const A = std.mem.Allocator;
const V = std.json.Value;
const Text = []const u8;
const max_uri_or_cursor = 16 * 1024;
const max_items = 1024;
const max_output = 512 * 1024;

pub const Method = enum {
    list_resources,
    list_resource_templates,
    read_resource,

    pub fn rpc(self: Method) Text {
        return switch (self) {
            .list_resources => "resources/list",
            .list_resource_templates => "resources/templates/list",
            .read_resource => "resources/read",
        };
    }
    fn field(self: Method) Text {
        return switch (self) {
            .list_resources => "resources",
            .list_resource_templates => "resourceTemplates",
            .read_resource => "contents",
        };
    }
};

pub fn definitions(a: A, capacity: usize) ![]tools.ToolDefinition {
    const defs = try a.alloc(tools.ToolDefinition, std.meta.tags(Method).len);
    inline for (comptime std.meta.tags(Method), 0..) |method, index| {
        const def = &defs[index];
        const read = comptime method == .read_resource;
        const input =
            \\{"type":"object","properties":{"server":{"type":"string","enum":[]},
        ++ if (read)
            \\"uri":{"type":"string"}},"required":["server","uri"],"additionalProperties":false}
        else
            \\"cursor":{"type":"string"}},"required":["server"],"additionalProperties":false}
        ;
        const output =
            \\{"type":"object","properties":{"server":{"type":"string"},
        ++ switch (method) {
            .list_resources =>
            \\"resources":{"type":"array","items":{"type":"object","properties":{"uri":{"type":"string"},"name":{"type":"string"},"mimeType":{"type":"string"}},"required":["uri","name"]}},"nextCursor":{"type":"string"}},"required":["server","resources"]}
            ,
            .list_resource_templates =>
            \\"resourceTemplates":{"type":"array","items":{"type":"object","properties":{"uriTemplate":{"type":"string"},"name":{"type":"string"},"mimeType":{"type":"string"}},"required":["uriTemplate","name"]}},"nextCursor":{"type":"string"}},"required":["server","resourceTemplates"]}
            ,
            .read_resource =>
            \\"contents":{"type":"array","items":{"oneOf":[
            \\{"type":"object","properties":{"uri":{"type":"string"},"mimeType":{"type":"string"},"text":{"type":"string"}},"required":["uri","text"]},
            \\{"type":"object","properties":{"uri":{"type":"string"},"mimeType":{"type":"string"},"blob":{"type":"string"}},"required":["uri","blob"]}
            \\]}}},"required":["server","contents"]}
            ,
        };
        def.* = .{
            .name = "mcp." ++ @tagName(method),
            .description = switch (method) {
                .list_resources => "List one page of resources. Pass nextCursor back to this method on the same server.",
                .list_resource_templates => "List one page of URI templates. Pass nextCursor back to this method on the same server.",
                .read_resource => "Read a resource from its server. Use text(item.text) or image({type:'image', mimeType:item.mimeType, data:item.blob}) for selected contents.",
            },
            .input_schema = try std.json.parseFromSliceLeaky(V, a, input, .{}),
            .output_schema = try std.json.parseFromSliceLeaky(V, a, output, .{}),
        };
        try names(def).ensureTotalCapacity(capacity);
    }
    return defs;
}

pub fn names(def: *tools.ToolDefinition) *std.json.Array {
    return &def.input_schema.object.getPtr("properties").?.object.getPtr("server").?.object.getPtr("enum").?.array;
}

fn string(v: V, key: Text) !Text {
    if (v != .object) return error.InvalidResource;
    const value = v.object.get(key) orelse return error.InvalidResource;
    return if (value == .string) value.string else error.InvalidResource;
}

fn optionalCursor(value: V, key: Text) !?Text {
    if (!value.object.contains(key)) return null;
    const cursor = try string(value, key);
    if (cursor.len > max_uri_or_cursor) return error.InvalidResource;
    return cursor;
}

pub const Request = struct {
    server: Text,
    method: Method,
    uri: ?Text = null,
    cursor: ?Text = null,

    pub fn parse(local: Text, args: V) !Request {
        const method = std.meta.stringToEnum(Method, local) orelse return error.InvalidResource;
        const server = try string(args, "server");
        if (server.len == 0 or server.len > 128) return error.InvalidResource;
        if (method == .read_resource) {
            const uri = try string(args, "uri");
            if (args.object.count() != 2 or uri.len == 0 or uri.len > max_uri_or_cursor) return error.InvalidResource;
            return .{ .server = server, .method = method, .uri = uri };
        }
        const cursor = try optionalCursor(args, "cursor");
        const expected_fields: usize = if (cursor == null) 1 else 2;
        if (args.object.count() != expected_fields) return error.InvalidResource;
        return .{ .server = server, .method = method, .cursor = cursor };
    }

    pub fn project(self: Request, a: A, result: V) !V {
        if (result != .object) return error.InvalidResource;
        const field = self.method.field();
        const list = result.object.get(field) orelse return error.InvalidResource;
        if (list != .array or list.array.items.len > max_items) return error.InvalidResource;

        // Bound the entire projected page before allocating any blob scratch space.
        var value: V = .{ .object = .empty };
        errdefer value.object.deinit(a);
        try value.object.put(a, "server", .{ .string = self.server });
        try value.object.put(a, field, list);
        if (self.method != .read_resource) {
            if (try optionalCursor(result, "nextCursor")) |cursor|
                try value.object.put(a, "nextCursor", .{ .string = cursor });
        }
        const size = tools.jsonSize(value) catch return error.InvalidResource;
        if (size > max_output) return error.InvalidResource;

        for (list.array.items) |item| {
            const uri = try string(item, if (self.method == .list_resource_templates) "uriTemplate" else "uri");
            if (uri.len == 0 or uri.len > max_uri_or_cursor) return error.InvalidResource;
            if (item.object.contains("mimeType")) _ = try string(item, "mimeType");
            if (self.method != .read_resource) {
                _ = try string(item, "name");
            } else {
                const binary = item.object.contains("blob");
                if (binary == item.object.contains("text")) return error.InvalidResource;
                const data = try string(item, if (binary) "blob" else "text");
                if (binary) {
                    const decoder = std.base64.standard.Decoder;
                    const len = decoder.calcSizeForSlice(data) catch return error.InvalidResource;
                    const scratch = try a.alloc(u8, len);
                    defer a.free(scratch);
                    decoder.decode(scratch, data) catch return error.InvalidResource;
                }
            }
        }
        return value;
    }
};

fn fixture(a: A, bytes: Text) !V {
    return std.json.parseFromSliceLeaky(V, a, bytes, .{});
}

test "resource helpers keep server selection and opaque pagination per method" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const defs = try definitions(a, 2);
    for (defs) |*def| {
        const servers = names(def);
        try t.expectEqual(0, servers.items.len);
        servers.appendAssumeCapacity(.{ .string = "Alpha" });
        servers.appendAssumeCapacity(.{ .string = "alpha" });
    }
    const cases = [_]struct { method: Method, rpc: Text, reply: Text }{
        .{ .method = .list_resources, .rpc = "resources/list", .reply =
        \\{"resources":[{"uri":"x:%2F","name":"item"}],"nextCursor":" +/=\u0000%2F ","server":"alpha"}
        },
        .{ .method = .list_resource_templates, .rpc = "resources/templates/list", .reply =
        \\{"resourceTemplates":[{"uriTemplate":"x:{id}","name":"pattern"}],"nextCursor":" +/=\u0000%2F "}
        },
    };
    for (cases) |case| {
        const local = @tagName(case.method);
        var args = try fixture(a, "{\"server\":\"Alpha\"}");
        const first = try Request.parse(local, args);
        try t.expectEqualStrings(case.rpc, first.method.rpc());
        try t.expectEqual(null, first.cursor);
        const page = try first.project(a, try fixture(a, case.reply));
        try t.expectEqualStrings("Alpha", try string(page, "server"));
        try t.expectEqual(1, page.object.get(case.method.field()).?.array.items.len);
        try args.object.put(a, "cursor", page.object.get("nextCursor").?);
        const next = try Request.parse(local, args);
        try t.expectEqualStrings(" +/=\x00%2F ", next.cursor.?);
        try t.expectEqualStrings("Alpha", next.server);
        try t.expectEqual(case.method, next.method);
        try t.expectEqual(null, next.uri);
        try args.object.put(a, "cursor", .{ .string = "" });
        try t.expectEqualStrings("", (try Request.parse(local, args)).cursor.?);
    }
}

test "resource reads preserve text and binary data and use the requested server" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    var args = try fixture(a,
        \\{"uri":"file:///a/../%2F?q=+#frag"}
    );
    const reply = try fixture(a,
        \\{"server":"unexpected","nextCursor":"unused","_meta":{},"contents":[{"uri":"x","text":"a\nb"},{"uri":"y","mimeType":"image/png","blob":"YQ=="}]}
    );
    for ([_]Text{ "Alpha", "alpha" }) |server| {
        try args.object.put(a, "server", .{ .string = server });
        const req = try Request.parse("read_resource", args);
        try t.expectEqualStrings("resources/read", req.method.rpc());
        try t.expectEqualStrings("file:///a/../%2F?q=+#frag", req.uri.?);
        try t.expectEqual(null, req.cursor);
        var result = try req.project(t.allocator, reply);
        defer result.object.deinit(t.allocator);
        try t.expectEqual(2, result.object.count());
        try t.expectEqualStrings(server, try string(result, "server"));
        const items = result.object.get("contents").?.array.items;
        try t.expectEqualStrings("a\nb", try string(items[0], "text"));
        try t.expectEqualStrings("YQ==", try string(items[1], "blob"));
        try t.expectEqualStrings("image/png", try string(items[1], "mimeType"));
    }
}

test "resource requests reject malformed or mixed routing parameters" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    for ([_]struct { Text, Text }{
        .{ "resources/list", "{\"server\":\"s\"}" },
        .{ "list_resources", "null" },
        .{ "list_resources", "{}" },
        .{ "list_resources", "{\"server\":\"\"}" },
        .{ "list_resources", "{\"server\":1}" },
        .{ "list_resources", "{\"server\":\"s\",\"uri\":\"x\"}" },
        .{ "list_resource_templates", "{\"server\":\"s\",\"cursor\":null}" },
        .{ "list_resource_templates", "{\"server\":\"s\",\"cursor\":\"\",\"extra\":1}" },
        .{ "read_resource", "{\"server\":\"s\"}" },
        .{ "read_resource", "{\"server\":\"s\",\"uri\":\"\"}" },
        .{ "read_resource", "{\"server\":\"s\",\"uri\":\"x\",\"cursor\":\"c\"}" },
    }) |case| try t.expectError(error.InvalidResource, Request.parse(case[0], try fixture(a, case[1])));
}

test "resource projection rejects malformed pages and ambiguous or invalid content" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    for ([_]struct { Method, Text }{
        .{ .list_resources, "[]" },
        .{ .list_resources, "{\"resources\":{}}" },
        .{ .list_resources, "{\"resources\":[null]}" },
        .{ .list_resources, "{\"resources\":[{\"uri\":\"x\"}]}" },
        .{ .list_resources, "{\"resources\":[],\"nextCursor\":false}" },
        .{ .list_resource_templates, "{\"resources\":[]}" },
        .{ .list_resource_templates, "{\"resourceTemplates\":[{\"uri\":\"x\",\"name\":\"a\"}]}" },
        .{ .list_resource_templates, "{\"resourceTemplates\":[{\"uriTemplate\":\"\",\"name\":\"a\"}]}" },
        .{ .read_resource, "{\"contents\":[{\"uri\":\"x\"}]}" },
        .{ .read_resource, "{\"contents\":[{\"uri\":\"x\",\"text\":false}]}" },
        .{ .read_resource, "{\"contents\":[{\"uri\":\"x\",\"mimeType\":1,\"text\":\"\"}]}" },
        .{ .read_resource, "{\"contents\":[{\"uri\":\"x\",\"blob\":\"YQ==\",\"text\":\"a\"}]}" },
        .{ .read_resource, "{\"contents\":[{\"uri\":\"x\",\"blob\":\"YQ=\"}]}" },
        .{ .read_resource, "{\"contents\":[{\"uri\":\"x\",\"text\":\"ok\"},{\"uri\":\"y\",\"blob\":\"?Q==\"}]}" },
    }) |case| {
        const req: Request = .{ .server = "s", .method = case[0] };
        try t.expectError(error.InvalidResource, req.project(t.allocator, try fixture(arena.allocator(), case[1])));
    }
}

test "resource limits include server, opaque fields, page length and serialized output" {
    const t = std.testing;
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const a = arena.allocator();
    const bytes = try a.alloc(u8, max_output);
    @memset(bytes, 'x');
    var args = try fixture(a, "{}");
    try args.object.put(a, "server", .{ .string = bytes[0..129] });
    try t.expectError(error.InvalidResource, Request.parse("list_resources", args));
    try args.object.put(a, "server", .{ .string = bytes[0..128] });
    const list = try Request.parse("list_resources", args);
    var page = try fixture(a, "{\"resources\":[]}");
    for ([_]usize{ max_uri_or_cursor, max_uri_or_cursor + 1 }) |len| {
        const v: V = .{ .string = bytes[0..len] };
        try args.object.put(a, "cursor", v);
        try page.object.put(a, "nextCursor", v);
        if (len == max_uri_or_cursor) {
            _ = try Request.parse("list_resources", args);
            _ = try list.project(a, page);
        } else {
            try t.expectError(error.InvalidResource, Request.parse("list_resources", args));
            try t.expectError(error.InvalidResource, list.project(a, page));
        }
    }
    _ = page.object.orderedRemove("nextCursor");
    const items = &page.object.getPtr("resources").?.array;
    const item = try fixture(a, "{\"uri\":\"x\",\"name\":\"n\"}");
    try items.appendNTimes(item, max_items);
    _ = try list.project(a, page);
    try items.append(item);
    try t.expectError(error.InvalidResource, list.project(a, page));

    const read: Request = .{ .method = .read_resource, .server = "s", .uri = "x" };
    const reply = try fixture(a, "{\"contents\":[{\"uri\":\"x\",\"text\":\"\"}]}");
    const overhead = try tools.jsonSize(try read.project(a, reply));
    const payload = reply.object.get("contents").?.array.items[0].object.getPtr("text").?;
    payload.* = .{ .string = bytes[0 .. max_output - overhead] };
    _ = try read.project(a, reply);
    bytes[0] = '\n'; // Escaping adds one byte to the serialized page.
    try t.expectError(error.InvalidResource, read.project(a, reply));
}

test "fuzz bounded resource arguments and replies" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var arena = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer arena.deinit();
            const a = arena.allocator();
            var buf: [2048]u8 = undefined;
            const bytes = buf[0..smith.slice(&buf)];
            core.wire.checkJsonBounds(a, bytes, buf.len, 512) catch return;
            const value = fixture(a, bytes) catch return;
            for (std.meta.tags(Method)) |method| {
                _ = Request.parse(@tagName(method), value) catch {};
                const req: Request = .{ .method = method, .server = "s" };
                _ = req.project(a, value) catch {};
            }
        }
    }.check, .{ .corpus = &.{
        \\{"server":"s","cursor":" +/="}
        ,
        \\{"server":"s","uri":"x"}
        ,
        \\{"contents":[{"uri":"x","blob":"YQ=="}]}
        ,
        \\{"resources":[{"uri":"x","name":"n"}],"nextCursor":""}
        ,
        \\{"resourceTemplates":[{"uriTemplate":"x:{id}","name":"n"}]}
    } });
}
