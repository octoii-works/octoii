//! Versioned host boundary. One serialized caller owns each Session.
const std = @import("std");
const kernel = @import("thread.zig");
const ids = @import("ids.zig");
const model = @import("model.zig");
const tools = @import("tools.zig");
const env = @import("env.zig");
const shell_api = @import("env/shell.zig");
const storage = @import("storage.zig");
const wire = @import("message/wire.zig");
const MemoryFS = @import("env/memory.zig").MemoryFS;
const encode = @import("embedding/output.zig");
const A = std.mem.Allocator;
const Text = []const u8;
const Json = std.json.Value;

pub const abi_version = 3;
pub const wire_version = 2;
pub const storage_version = 1;
pub const max_frame = 192 * 1024 * 1024;

const Environment = struct {
    id: Text,
    cwd: Text,
    root: ?Text = null,
    home: ?Text = null,
    platform: ?Text = null,
    path_style: env.PathStyle = .posix,
    writable: bool = false,
    shell: ?struct { name: Text, binding: Text } = null,

    fn describe(e: Environment, fs: *MemoryFS) env.ExecutionEnv {
        var view = fs.interface(e.id);
        view.path_style = e.path_style;
        if (!e.writable) view.write = null;
        return .{
            .cwd = e.cwd,
            .home = e.home,
            .root = e.root,
            .platform = e.platform,
            .fs = view,
            .shell = if (e.shell) |s| .{ .name = s.name, .binding = s.binding, .context = fs, .exec_fn = externalShell } else null,
        };
    }

    fn externalShell(_: *anyopaque, _: std.Io, _: A, _: shell_api.Command, _: shell_api.ExecOptions, _: ?shell_api.Progress) anyerror!shell_api.ExecResult {
        return error.HostEffect;
    }
};

const Options = struct {
    id: ids.ThreadId,
    model: model.ModelRef,
    instructions: Text = kernel.default_system,
    source: ?Text = null,
    model_options: model.ModelOptions = .{},
    images: model.ImageInput = .all,
    compaction_model: ?model.Binding = null,
    context_window: ?u32 = null,
    max_output_tokens: ?u32 = null,
    reserve_tokens: u32 = 16384,
    keep_recent_tokens: u32 = 20000,
    retry_policy: model.RetryPolicy = .{},
    durable: bool = false,
    env: ?Environment = null,
    hooks: tools.Hooks = .{},
    code_mode: bool = false,
    disabled_tools: []const Text = &.{},
    output_retention_days: ?u32 = null,
    output_directory: ?Text = null,
    external_tools: []const tools.ToolDefinition = &.{},
    offline_namespaces: []const Text = &.{},

    fn options(o: Options, fs: *MemoryFS) kernel.Options {
        var result: kernel.Options = undefined;
        inline for (@typeInfo(kernel.Options).@"struct".field_names) |name| {
            if (comptime std.mem.eql(u8, name, "env")) {
                result.env = if (o.env) |e| e.describe(fs) else null;
            } else @field(result, name) = @field(o, name);
        }
        return result;
    }
};

fn envelope(a: A, bytes: Text, key: Text, limit: usize) !Json {
    try wire.checkJsonBounds(a, bytes, limit, 512 * 1024);
    const obj = try std.json.parseFromSliceLeaky(Json, a, bytes, .{ .parse_numbers = false, .allocate = .alloc_always });
    if (obj != .object or obj.object.count() != 3) return error.InvalidMessage;
    if (try wire.read(u32, a, obj.object.get("wire") orelse return error.MissingField) != wire_version or
        try wire.read(u32, a, obj.object.get("storage") orelse return error.MissingField) != storage_version) return error.VersionMismatch;
    return obj.object.get(key) orelse error.MissingField;
}

pub const Session = struct {
    thread: kernel.Thread,
    fs: MemoryFS,
    pending: ?[]const kernel.Output = null,
    bytes: Text = "",
    files: []const storage.Attachment = &.{},

    pub fn create(gpa: A, bytes: Text) !*Session {
        var temp = std.heap.ArenaAllocator.init(gpa);
        defer temp.deinit();
        const a = temp.allocator();
        const opts = try wire.read(Options, a, try envelope(a, bytes, "options", 4 * 1024 * 1024));
        const self = try gpa.create(Session);
        errdefer gpa.destroy(self);
        self.* = .{ .fs = .{ .gpa = gpa }, .thread = undefined };
        self.thread = try kernel.Thread.init(gpa, opts.options(&self.fs));
        return self;
    }

    pub fn destroy(self: *Session) void {
        const gpa = self.fs.gpa;
        gpa.free(self.bytes);
        self.fs.gpa.free(self.files);
        self.thread.deinit();
        self.fs.deinit();
        gpa.destroy(self);
    }

    pub fn step(self: *Session, bytes: Text) !void {
        if (self.pending != null) return error.OutputPending;
        var temp = std.heap.ArenaAllocator.init(self.fs.gpa);
        defer temp.deinit();
        const a = temp.allocator();
        const item = try envelope(a, bytes, "input", max_frame);
        if (item != .object) return error.InvalidMessage;
        const tag = item.object.get("type") orelse return error.MissingField;
        if (tag != .string) return error.InvalidMessage;
        if (std.mem.eql(u8, tag.string, "restore")) {
            const data = try wire.read(struct { type: Text, timestamp: u64 }, a, item);
            try self.accept(try self.thread.restore(data.timestamp));
        } else if (std.mem.eql(u8, tag.string, "replace_bindings")) {
            const data = try wire.read(struct { type: Text, external_tools: []const tools.ToolDefinition, offline_namespaces: []const Text = &.{} }, a, item);
            try self.thread.replaceBindings(data.external_tools, data.offline_namespaces);
            try self.accept(&.{});
        } else if (std.mem.eql(u8, tag.string, "replace_env")) {
            const data = try wire.read(struct { type: Text, env: ?Environment }, a, item);
            try self.accept(try self.thread.replaceEnv(if (data.env) |e| e.describe(&self.fs) else null));
        } else if (std.mem.eql(u8, tag.string, "cancel_env_change")) {
            const data = try wire.read(struct { type: Text, ticket: ids.Ticket }, a, item);
            self.thread.cancelEnvChange(data.ticket);
            try self.accept(&.{});
        } else {
            const input = try wire.read(kernel.Input, a, item);
            if (input == .tool_result and input.tool_result.image_bytes != null) return error.InvalidMessage;
            try self.accept(try self.thread.step(input));
        }
    }

    pub fn forkFrom(self: *Session, parent: *const Session, timestamp: u64) !void {
        if (self.pending != null or parent.pending != null) return error.OutputPending;
        try self.accept(try self.thread.forkFrom(&parent.thread, timestamp));
    }

    fn accept(self: *Session, outputs: []const kernel.Output) !void {
        self.fs.gpa.free(self.bytes);
        self.fs.gpa.free(self.files);
        self.bytes = "";
        self.files = &.{};
        self.pending = outputs;
        try self.retry();
    }

    pub fn retry(self: *Session) !void {
        const outputs = self.pending orelse return error.NoPendingOutput;
        const result = encode.frame(self.fs.gpa, outputs) catch return error.OutputPending;
        self.bytes = result.data;
        self.files = result.files;
        self.pending = null;
    }
};

const fixture =
    \\{"wire":2,"storage":1,"options":{"id":"00000000000070008000000000000001","model":"local/demo"}}
;
test "version and shape rejection leave an embedded session untouched" {
    const t = std.testing;
    const session = try Session.create(t.allocator, fixture);
    defer session.destroy();
    try t.expectError(error.VersionMismatch, session.step(
        \\{"wire":1,"storage":1,"input":{"type":"cancel","turn":"1","timestamp":0}}
    ));
    try t.expectError(error.UnknownField, session.step(
        \\{"wire":2,"storage":1,"input":{"type":"prompt","timestamp":0,"content":[],"bad":1}}
    ));
    try session.step(
        \\{"wire":2,"storage":1,"input":{"type":"prompt","timestamp":1,"content":[{"type":"text","text":"hello"}]}}
    );
    try t.expect(std.mem.find(u8, session.bytes, "\"type\":\"input_accepted\"") != null);
}

test "output allocation failure pauses a consumed input until encoding succeeds" {
    const t = std.testing;
    var allocator = t.FailingAllocator.init(t.allocator, .{});
    const session = try Session.create(allocator.allocator(), fixture);
    defer session.destroy();
    const out = try session.thread.step(.{ .prompt = .{ .timestamp = 1, .content = &.{.{ .text = .{ .text = "once" } }} } });
    const next = session.thread.sequence.next;
    allocator.fail_index = allocator.alloc_index;
    try t.expectError(error.OutputPending, session.accept(out));
    try t.expectEqual(0, session.bytes.len);
    try t.expectError(error.OutputPending, session.step("{}"));
    allocator.fail_index = std.math.maxInt(usize);
    try session.retry();
    try t.expectEqual(next, session.thread.sequence.next);
    try t.expectEqual(1, std.mem.count(u8, session.bytes, "\"type\":\"input_accepted\""));
    try t.expectError(error.NoPendingOutput, session.retry());
}

test "embedded event frame has a stable envelope and exact decimal identities" {
    const t = std.testing;
    const result = try encode.frame(t.allocator, &.{
        .{ .event = .{ .committed = .{ .position = .{ .revision = 27, .segment = 3, .offset = 48213 }, .entries = &.{} } } },
        .{ .event = .{ .input_accepted = .{ .entry = @fromBackingInt(7), .turn = @fromBackingInt(1) } } },
    });
    defer t.allocator.free(result.data);
    defer t.allocator.free(result.files);
    try t.expectEqualStrings(
        \\{"wire":2,"storage":1,"outputs":[{"event":{"type":"committed","position":{"revision":"27","segment":3,"offset":"48213"},"entries":[],"attachments":[]}},{"event":{"type":"input_accepted","entry":"7","turn":"1"}}]}
    , result.data);
}

test "fuzz bounded host frames and input discriminators" {
    try std.testing.fuzz({}, struct {
        fn check(_: void, smith: *std.testing.Smith) !void {
            var temp = std.heap.ArenaAllocator.init(std.testing.allocator);
            defer temp.deinit();
            const a = temp.allocator();
            var buf: [2048]u8 = undefined;
            const raw = buf[0..smith.slice(&buf)];
            const item = envelope(a, raw, "input", buf.len) catch return;
            _ = wire.read(kernel.Input, a, item) catch {};
        }
    }.check, .{});
}

test "neither output allocation exposes a partial event frame or attachment table" {
    const t = std.testing;
    const attachments = [_]storage.Attachment{
        storage.Attachment.init(.output, "complete text"),
        storage.Attachment.init(.image, "image fixture"),
    };
    const out = [_]kernel.Output{
        .{ .event = .{ .committed = .{ .position = .{ .revision = 8 }, .entries = &.{}, .attachments = &attachments } } },
        .{ .event = .{ .step_start = .{ .id = @fromBackingInt(3) } } },
    };
    const expected = try encode.frame(t.allocator, &out);
    defer t.allocator.free(expected.files);
    defer t.allocator.free(expected.data);
    for (0..2) |index| {
        var allocator = t.FailingAllocator.init(t.allocator, .{});
        const session = try Session.create(allocator.allocator(), fixture);
        defer session.destroy();
        allocator.fail_index = allocator.alloc_index + index;
        try t.expectError(error.OutputPending, session.accept(&out));
        try t.expectEqual(0, session.bytes.len);
        try t.expectEqual(0, session.files.len);
        try t.expectError(error.OutputPending, session.step("{}"));
        allocator.fail_index = std.math.maxInt(usize);
        try session.retry();
        try t.expectEqualStrings(expected.data, session.bytes);
        try t.expectEqualDeep(expected.files, session.files);
        try t.expectError(error.NoPendingOutput, session.retry());
    }
}
