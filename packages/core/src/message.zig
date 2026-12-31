//! RFC-0002 messages. The history entry owns identity, time and turn membership.
const std = @import("std");
const ids = @import("ids.zig");
const model = @import("model.zig");
const tools = @import("tools.zig");
const wire = @import("message/wire.zig");
const Json = std.json.Value;
const Allocator = std.mem.Allocator;

pub const Content = union(enum) {
    text: Text,
    image: Image,
};

pub const Text = struct { text: []const u8 };
pub const Image = struct {
    blob: []const u8,
    mime_type: []const u8,
    width: u32,
    height: u32,
};

pub const AssistantContent = union(enum) {
    text: Text,
    reasoning: struct { text: []const u8, provider_data: ?Json = null },
    tool_call: ToolCall,
};

pub const ToolCall = struct {
    id: ids.CallId,
    name: []const u8,
    arguments: Json,
    provider_data: ?Json = null,
};

pub const Section = struct {
    name: []const u8,
    // An explicit null removes this section from the previous baseline.
    content: ?[]const u8,
};

pub const SystemMessage = struct {
    content: ?[]const u8 = null,
    sections: []const Section = &.{},
    tools_added: []const tools.ToolDefinition = &.{},
    tools_removed: []const []const u8 = &.{},
};

pub const UserMessage = struct { content: []const Content };

pub const AssistantMessage = struct {
    source: ?[]const u8 = null,
    model: model.ModelRef,
    content: []const AssistantContent,
    stop_reason: enum { stop, tool_calls, length, refusal },
    usage: ?model.Usage = null,
};

pub const Diagnostic = struct {
    severity: enum { info, warn, @"error" },
    code: ?[]const u8 = null,
    message: []const u8,
};

pub const ToolResultMessage = struct {
    call_id: ids.CallId,
    name: []const u8,
    status: tools.ToolStatus,
    content: []const Content,
    details: ?Json = null,
    diagnostics: []const Diagnostic = &.{},
    usage: ?model.Usage = null,
};

pub const Message = union(enum) {
    system: SystemMessage,
    user: UserMessage,
    assistant: AssistantMessage,
    tool_result: ToolResultMessage,

    /// Owns all slices, including nested JSON. Release the result with deinit().
    pub fn decode(gpa: Allocator, bytes: []const u8) !std.json.Parsed(Message) {
        return wire.decode(Message, gpa, bytes);
    }

    /// Returns a compact UTF-8 message owned by the caller.
    pub fn encode(self: Message, gpa: Allocator) ![]u8 {
        return wire.encode(gpa, self);
    }
};

const testing = std.testing;

const examples = [_][]const u8{
    \\{"role":"user","content":[{"type":"text","text":"Read README.md"}]}
    ,
    \\{"role":"system","content":"You are Octoii.","sections":[{"name":"instructions","content":"Run tests."}]}
    ,
    \\{"role":"assistant","model":"example/model","content":[{"type":"text","text":"Checking the file."},{"type":"tool_call","id":"5","name":"read","arguments":{"path":"README.md"},"providerData":{"callId":"call_xyz"}}],"stopReason":"tool_calls","usage":{"input":120,"output":24}}
    ,
    \\{"role":"tool_result","callId":"5","name":"read","status":"completed","content":[{"type":"text","text":"# Octoii"}],"details":{"bytes":8}}
    ,
};

fn roundTrip(gpa: Allocator, data: []const u8) !void {
    const parsed = try Message.decode(gpa, data);
    defer parsed.deinit();
    const bytes = try parsed.value.encode(gpa);
    defer gpa.free(bytes);
    try testing.expectEqualStrings(data, bytes);
}

test "RFC-0002 golden messages and allocation failures" {
    for (examples) |data| try testing.checkAllAllocationFailures(testing.allocator, roundTrip, .{data});
}

test "a removed section is distinct from an omitted field" {
    try roundTrip(testing.allocator,
        \\{"role":"system","sections":[{"name":"skills","content":null}],"toolsRemoved":["shell"]}
    );
    try roundTrip(testing.allocator,
        \\{"role":"system","toolsAdded":[{"name":"read","description":"Read a file.","inputSchema":{"type":"object"},"executionMode":"parallel","replay":"safe"}]}
    );
}

test "multimodal input keeps block order and image references" {
    try roundTrip(testing.allocator,
        \\{"role":"user","content":[{"type":"text","text":"before"},{"type":"image","blob":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","mimeType":"image/png","width":3,"height":2},{"type":"text","text":"after"}]}
    );
}

test "decoded data outlives the input and keeps exact tool numbers" {
    const original =
        \\{"role":"assistant","model":"router/vendor/model","content":[{"type":"reasoning","text":"summary"},{"type":"text","text":"a"},{"type":"text","text":"b"},{"type":"tool_call","id":"9007199254740993","name":"example","arguments":{"n":900719925474099312345,"x":1.234567890123456789}}],"stopReason":"tool_calls","usage":{"input":0,"cacheRead":12}}
    ;
    var mutable = original.*;
    const parsed = try Message.decode(testing.allocator, &mutable);
    defer parsed.deinit();
    @memset(&mutable, 0);
    const response = parsed.value.assistant;
    try testing.expectEqualStrings("vendor/model", response.model.id);
    try testing.expectEqual(0, response.usage.?.input.?);
    try testing.expect(response.usage.?.output == null);
    const bytes = try parsed.value.encode(testing.allocator);
    defer testing.allocator.free(bytes);
    try testing.expectEqualStrings(original, bytes);
}

test "tool failure diagnostics and program values stay separate" {
    try roundTrip(testing.allocator,
        \\{"role":"tool_result","callId":"9","name":"shell","status":"interrupted","content":[],"diagnostics":[{"severity":"warn","code":"interrupted","message":"Outcome unknown."}]}
    );
}

test "reject wrong shapes, role mismatches and duplicate fields" {
    for ([_][]const u8{
        \\{"role":"user","role":"system","content":[]}
        ,
        \\{"role":"user","content":[],"turn":"1"}
        ,
        \\{"role":"user","content":[{"type":"reasoning","text":"x"}]}
        ,
        \\{"role":"user","content":[{"type":"text","text":[97]}]}
        ,
        \\{"role":"system","sections":[{"name":"instructions"}]}
        ,
        \\{"role":"tool_result","callId":1,"name":"read","status":"completed","content":[]}
        ,
        \\{"role":"assistant","model":"x/","content":[],"stopReason":"stop"}
        ,
        \\{"role":"assistant","model":"x/y","content":[],"stopReason":"stop","usage":{"cost":{"source":"provider","total":-1}}}
        ,
    }) |bad| {
        if (Message.decode(testing.allocator, bad)) |v| {
            defer v.deinit();
            return error.UnexpectedSuccess;
        } else |err| if (err == error.OutOfMemory) return err;
    }
}

test "reject size, depth and item count before materialization" {
    const too_large = try testing.allocator.alloc(u8, 1024 * 1024 + 1);
    defer testing.allocator.free(too_large);
    try testing.expectError(error.MessageTooLarge, Message.decode(testing.allocator, too_large));
    const open: [33]u8 = @splat('[');
    const close: [33]u8 = @splat(']');
    const deep = open ++ "0" ++ close;
    try testing.expectError(error.MessageTooLarge, Message.decode(testing.allocator, deep));
    var wide: [32771]u8 = undefined;
    wide[0] = '[';
    for (0..16384) |i| @memcpy(wide[1 + 2 * i ..][0..2], "0,");
    @memcpy(wide[32769..], "0]");
    try testing.expectError(error.MessageTooLarge, Message.decode(testing.allocator, &wide));
}

test "fuzz message decoding and canonical round trips" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var input: [1024]u8 = undefined;
            const data = input[0..smith.slice(&input)];
            const parsed = Message.decode(testing.allocator, data) catch return;
            defer parsed.deinit();
            const bytes = parsed.value.encode(testing.allocator) catch |err| switch (err) {
                error.MessageTooLarge => return,
                else => return err,
            };
            defer testing.allocator.free(bytes);
            try roundTrip(testing.allocator, bytes);
        }
    }.check, .{});
}

test "opaque null differs from absence and host values cannot inject JSON" {
    try roundTrip(testing.allocator,
        \\{"role":"tool_result","callId":"1","name":"read","status":"failed","content":[],"details":null}
    );
    var result: Message = .{ .tool_result = .{
        .call_id = try ids.CallId.parse("1"),
        .name = "read",
        .content = &.{},
        .status = .failed,
        .details = .{ .number_string = "1, \"extra\": 2" },
    } };
    try testing.expectError(error.InvalidMessage, result.encode(testing.allocator));
    result.tool_result.details = .{ .string = "\xff" };
    try testing.expectError(error.InvalidMessage, result.encode(testing.allocator));
}
