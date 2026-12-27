//! A frozen tool catalogue and an ordered, replayable delivery journal (RFC-0003).
const std = @import("std");
const ev = @import("events.zig");
const core = @import("thread.zig");
const js = @import("codemode.zig");
const Image = @import("model.zig").Image;
const Allocator = std.mem.Allocator;

pub const Script = struct {
    parent: ev.Ticket,
    input: js.Input,
    entries: std.ArrayList(js.Entry) = .empty,
    images: []const Image = &.{},
    pending: ?Pending = null,
    bytes: usize = 0,
    cursor: u16 = 0,

    pub const Pending = ev.ScriptPending;
    pub const Progress = union(enum) { yielded, child: ev.Action, batch: []const Pending, end: ev.Result };

    fn register(arena: Allocator, names: *std.ArrayList([]const u8), name: []const u8) !void {
        if (name.len == 0 or name.len > 128 or !std.unicode.utf8ValidateSlice(name) or
            @import("root.zig").BuiltinTool.fromName(name) != null) return error.InvalidBinding;
        for ([_][]const u8{ "external", "search", "describe", "history", "history.search", "__proto__", "then" }) |reserved|
            if (std.mem.eql(u8, name, reserved)) return error.InvalidBinding;
        for (names.items) |previous| if (std.mem.eql(u8, previous, name)) return error.InvalidBinding;
        try names.append(arena, try arena.dupe(u8, name));
    }

    pub fn start(arena: Allocator, parent: ev.Ticket, tools: ev.ToolSet, seed: u32, ext_bindings: []const @import("registry.zig").Binding, ext_names: []const []const u8, code: []const u8, now: u64) !*Script {
        var names: std.ArrayList([]const u8) = .empty;
        inline for (@typeInfo(ev.ToolSet).@"struct".field_names) |field| {
            if (comptime !std.mem.eql(u8, field, "execute")) {
                if (@field(tools, field)) try names.append(arena, field);
            }
        }
        if (ext_bindings.len > 128 or ext_names.len > 128 - ext_bindings.len) return error.TooManyBindings;
        for (ext_names) |name| try register(arena, &names, name);
        var bytes: usize = 0;
        for (ext_bindings) |binding| {
            try register(arena, &names, binding.name);
            try binding.validate(arena, null);
            bytes += binding.input_schema.len + binding.description.len;
            if (bytes > 128 * 1024) return error.CatalogLimit;
        }
        const specs = @import("tool_spec.zig");
        var bindings: std.ArrayList(@import("registry.zig").Binding) = .empty;
        try bindings.appendSlice(arena, ext_bindings);
        inline for (@typeInfo(ev.Action).@"union".field_names, @typeInfo(ev.Action).@"union".field_types) |name, Args| {
            if (comptime !@hasField(ev.ToolSet, name) or std.mem.eql(u8, name, "execute")) continue;
            if (@field(tools, name)) try bindings.append(arena, .{
                .name = name,
                .version = 1,
                .description = specs.description(name, true),
                .input_schema = try std.json.Stringify.valueAlloc(arena, try specs.schema(arena, Args), .{}),
            });
        }
        const script = try arena.create(Script);
        script.* = .{
            .parent = parent,
            .input = .{
                .code = code,
                .names = names.items,
                .bindings = bindings.items,
                .now = now,
                .seed = seed ^ @as(u32, @truncate(parent.operation.toU64())),
            },
        };
        return script;
    }

    pub fn settle(self: *Script, arena: Allocator, result: ev.Result, display: ?[]const u8) !void {
        try self.deliver(arena, self.pending orelse return error.NoPendingCall, result, display);
        self.pending = null;
    }

    pub fn deliver(self: *Script, arena: Allocator, call: Pending, result: ev.Result, display: ?[]const u8) !void {
        if (result.text.len > js.max_output) return error.OutputLimit;
        const reason: ?[]const u8 = if (result.rejection == .invalid_arguments) result.text else if (result.rejection) |r| @tagName(r) else if (result.outcome != .ok)
            (if (result.text.len > 0) result.text else @tagName(result.outcome))
        else
            null;
        const Attachment = struct { index: usize, width: u32, height: u32, mimeType: []const u8 };
        var attachment: ?Attachment = null;
        var images = self.images;
        if (reason == null) if (result.image) |raw| {
            if (self.images.len >= 2) return error.ImageLimit;
            const img = try Image.inspect(raw.data) orelse return error.InvalidImage;
            const list = try arena.alloc(Image, self.images.len + 1);
            @memcpy(list[0..self.images.len], self.images);
            list[self.images.len] = img;
            list[self.images.len].data = try arena.dupe(u8, img.data);
            attachment = .{ .index = self.images.len, .width = img.width, .height = img.height, .mimeType = img.format.mimeType() };
            images = list;
        };
        const encoded = try std.json.Stringify.valueAlloc(arena, .{
            .id = call.id,
            .@"error" = reason,
            .text = if (reason == null) result.text else "",
            .display = display,
            .image = attachment,
            .version = result.version,
            .nextOffset = result.next_offset,
            .exitCode = result.exit_code,
            .outputPath = result.output_path,
            .truncated = result.truncated,
        }, .{});
        if (encoded.len + self.bytes > 1024 * 1024) return error.JournalLimit;
        try self.entries.append(arena, .{ .id = call.id, .name = call.name, .args = call.args, .settlement = encoded });
        self.images = images;
        self.bytes += encoded.len;
    }

    fn decode(self: *Script, arena: Allocator, call: js.Call) !Pending {
        if (call.id >= js.max_calls or call.args.len > js.max_output) return error.ScriptLimit;
        const args = try arena.dupe(u8, call.args);
        if (std.mem.eql(u8, call.name, "history.search")) {
            return .{ .id = call.id, .name = "history.search", .args = args, .action = .{ .external = .{ .name = "history.search", .arguments = args, .read_only = true } } };
        }
        for (self.input.names) |name| {
            if (!std.mem.eql(u8, name, call.name)) continue;
            var action: ev.Action = if (@import("root.zig").BuiltinTool.fromName(name) != null)
                try core.admitCall(arena, .{ .name = name, .arguments = args })
            else
                .{ .external = .{ .name = name, .arguments = args } };
            if (action != .external) return .{ .id = call.id, .name = name, .args = args, .action = action };
            for (self.input.bindings) |b| if (std.mem.eql(u8, b.name, name)) {
                b.validate(arena, args) catch |err| {
                    action = try core.invalidCall(arena, .{ .name = name, .arguments = args }, err);
                    break;
                };
                action.external.version = b.version;
                action.external.read_only = b.read_only;
                action.external.parallel = b.parallel;
                break;
            };
            return .{ .id = call.id, .name = name, .args = args, .action = action };
        }
        return error.UnknownBinding;
    }

    fn verifyCall(calls: []const js.Call, pending: Pending) !void {
        for (calls) |call| {
            if (call.id != pending.id) continue;
            if (!std.mem.eql(u8, call.name, pending.name) or !std.mem.eql(u8, call.args, pending.args))
                return error.ReplayConflict;
            return;
        }
        return error.ReplayConflict;
    }

    /// Replay only the recorded prefix. No host effect is allowed until
    /// outstanding requests match the identities and arguments on disk.
    pub fn verifyResume(self: *const Script, gpa: Allocator, slots: []const core.Slot) !void {
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const step = try js.replay(scratch.allocator(), self.input, self.entries.items);
        const calls = switch (step) {
            .calls, .abandoned => |calls| calls,
            else => return error.ReplayConflict,
        };
        if (slots.len == 0) return verifyCall(calls, self.pending orelse return error.ReplayConflict);
        if (self.pending != null) return error.ReplayConflict;
        var seen: [js.max_calls]bool = @splat(false);
        for (slots) |slot| {
            const pending = slot.pending orelse return error.ReplayConflict;
            if (pending.id >= seen.len or seen[pending.id]) return error.ReplayConflict;
            seen[pending.id] = true;
            if (slot.stage != .done) try verifyCall(calls, pending);
        }
    }

    pub fn next(self: *Script, gpa: Allocator, arena: Allocator, suspended: bool, live: *?*js.Machine) !Progress {
        var scratch = std.heap.ArenaAllocator.init(gpa);
        defer scratch.deinit();
        const step = try js.drive(gpa, scratch.allocator(), self.input, self.entries.items, self.cursor, suspended, live);
        switch (step) {
            .yielded => |cursor| {
                self.cursor = cursor;
                return .yielded;
            },
            .done, .failed => |text| return .{ .end = .{ .outcome = if (step == .done) .ok else .failed, .text = try gpa.dupe(u8, text) } },
            .image => |selection| {
                if (selection.index >= self.images.len) return error.InvalidImage;
                var image = self.images[selection.index];
                image.data = try gpa.dupe(u8, image.data);
                errdefer gpa.free(image.data);
                return .{ .end = .{ .outcome = .ok, .image = image, .text = try gpa.dupe(u8, selection.text) } };
            },
            .abandoned => return error.UnsettledCalls,
            .calls => |calls| {
                if (self.entries.items.len + calls.len > js.max_calls) return error.ScriptLimit;
                const batch = try arena.alloc(Pending, calls.len);
                var parallel = calls.len > 1;
                for (calls, batch) |call, *slot| {
                    slot.* = try self.decode(arena, call);
                    if (!slot.action.parallelSafe()) parallel = false;
                }
                if (parallel) return .{ .batch = batch };
                self.pending = batch[0];
                return .{ .child = batch[0].action };
            },
        }
    }
};
