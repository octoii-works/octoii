//! Transactional boundary for C and Wasm. A candidate owns a complete
//! transition until both its serialized effects and recovery image exist.
const std = @import("std");
const core = @import("thread.zig");
const Journal = @import("journal.zig").Journal;
const storage = @import("storage.zig");
const cbor = @import("state_cbor.zig");
const Allocator = std.mem.Allocator;
pub const wire_version = 6;
const state_version = 6;
pub const max_input = 8 * 1024 * 1024;
pub const max_image = 9 * 1024 * 1024;
pub const Format = enum { json, cbor };
pub const Setup = struct { v: u8, id: core.ThreadId, options: core.Options = .{} };
pub const Input = struct { v: u8, event: core.Event };
pub const Batch = struct {
    v: u8 = wire_version,
    status: core.Status,
    turn: u64,
    effects: []const core.Effect,
    reconcile: ?core.Invocation = null,
};

/// Project provider-specific fields on a scratch copy. The checkpoint keeps
/// original item identities for a later return to the original binding.
pub fn projectEffects(arena: Allocator, effects: []const core.Effect) ![]const core.Effect {
    for (effects, 0..) |effect, i| {
        if (effect != .request_model) continue;
        const binding = effect.request_model.binding;
        const batch = try arena.dupe(core.Effect, effects);
        const messages = try arena.dupe(core.Message, effect.request_model.messages);
        for (messages) |*message| switch (message.*) {
            .reply => |reply| {
                if (!std.mem.eql(u8, &reply.binding, &binding.provider_identity))
                    message.* = .{ .assistant = reply.text };
            },
            .call => |*call| {
                if (call.origin) |origin| {
                    if (!std.mem.eql(u8, &origin.binding, &binding.provider_identity)) call.origin = null;
                }
            },
            .result => |*result| {
                if (!binding.image_input and result.value.image != null) {
                    result.value.image = null;
                    result.value.truncated = true;
                    if (result.value.text.len == 0) result.value.text = "ImageInputUnsupported";
                }
            },
            else => {},
        };
        batch[i].request_model.messages = messages;
        return batch;
    }
    return effects;
}

const Image = struct {
    id: core.ThreadId,
    tools: core.ToolSet,
    binding: core.ModelBinding,
    phase: core.Phase,
    pages: []const []const u8,
    checkpoint: []const u8,
    objects: []const []const u8,
    refs: []const u32,
};
const Envelope = struct { version: u8, digest: [32]u8, payload: []const u8 };

fn hash(bytes: []const u8) [32]u8 {
    var result: [32]u8 = undefined;
    std.crypto.hash.Blake3.hash(bytes, &result, .{});
    return result;
}

fn decodeJson(comptime T: type, a: Allocator, bytes: []const u8) !T {
    if (bytes.len == 0 or bytes.len > max_input) return error.InvalidLength;
    var scanner = std.json.Scanner.initCompleteInput(a, bytes);
    defer scanner.deinit();
    var n: usize = 0;
    while (try scanner.next() != .end_of_document) {
        n += 1;
        if (n > 65536 or scanner.stackHeight() > 32) return error.InvalidLength;
    }
    return std.json.parseFromSliceLeaky(T, a, bytes, .{ .allocate = .alloc_always });
}

fn checkTools(capabilities: core.ToolSet, enabled: core.ToolSet) !void {
    inline for (@typeInfo(core.ToolSet).@"struct".field_names) |key| {
        if (@field(enabled, key) and !@field(capabilities, key)) return error.UnsupportedCapability;
    }
}

fn save(a: Allocator, scratch: Allocator, j: *Journal, t: *core.Thread) ![]u8 {
    const pages = try scratch.alloc([]const u8, j.store_data.entries.items.len);
    for (j.store_data.entries.items, pages) |entry, *page| page.* = entry.change.jsonl;
    const blobs = &j.attachments;
    const refs = try scratch.alloc(u32, blobs.refs.items.len);
    var objects: std.ArrayList([]const u8) = .empty;
    var indices: std.AutoHashMapUnmanaged([32]u8, u32) = .empty;
    for (blobs.refs.items, refs) |ref, *idx| {
        const found = try indices.getOrPut(scratch, ref.key);
        if (!found.found_existing) {
            found.value_ptr.* = @intCast(objects.items.len);
            try objects.append(scratch, (blobs.blobs.get(ref.key) orelse return error.Corrupt).bytes);
        }
        idx.* = found.value_ptr.*;
    }
    const payload = try cbor.encode(scratch, Image{
        .id = t.id,
        .tools = t.options.tools,
        .binding = core.ModelBinding.from(t.options),
        .phase = t.phase,
        .pages = pages,
        .checkpoint = j.store_data.entries.items[pages.len - 1].change.checkpoint,
        .objects = objects.items,
        .refs = refs,
    });
    return cbor.encode(a, Envelope{ .version = state_version, .digest = hash(payload), .payload = payload });
}

fn load(a: Allocator, scratch: Allocator, j: *Journal, setup: Setup, bytes: []const u8, restart: bool) !core.Thread {
    const envelope = try cbor.decode(Envelope, scratch, bytes);
    if (envelope.version != state_version) return error.UnsupportedVersion;
    if (!std.mem.eql(u8, &envelope.digest, &hash(envelope.payload))) return error.Corrupt;
    const state = try cbor.decode(Image, scratch, envelope.payload);
    if (state.id != setup.id or state.pages.len == 0) return error.Corrupt;
    try checkTools(setup.options.tools, state.tools);
    var options = setup.options;
    options.tools = state.tools;
    options.provider_identity = state.binding.provider_identity;
    options.image_input = state.binding.image_input;
    for (state.refs) |idx| {
        if (idx >= state.objects.len) return error.Corrupt;
        _ = try j.attachments.put(a, state.objects[idx]);
    }
    var cursor: storage.HistoryCursor = .{};
    for (state.pages, 1..) |page, revision| {
        const next = try storage.advance(a, cursor, page);
        _ = try j.store_data.commit(a, .{
            .thread = setup.id,
            .expected_revision = revision - 1,
            .revision = revision,
            .commit_id = @fromBackingInt(revision),
            .before = cursor,
            .after = next,
            .jsonl = page,
            .checkpoint = if (revision == state.pages.len) state.checkpoint else "",
        });
        cursor = next;
    }
    var t = try j.restore(a, options);
    errdefer t.deinit();
    const restored_phase: core.Phase = if (state.phase == .tool) .uncertain else state.phase;
    if (restored_phase != t.phase) return error.Corrupt;
    // Continuations within one instance already hold the dispatch permit.
    if (!restart) {
        t.phase = state.phase;
        t.restored = false;
    }
    return t;
}

pub const Handle = struct {
    gpa: Allocator,
    owned: std.heap.ArenaAllocator,
    setup: Setup,
    image: []const u8 = "",
    output: []const u8 = "",
    status: core.Status = .idle,
    turn: u64 = 0,
    busy: bool = false,
    machine: ?*@import("codemode.zig").Machine = null,

    pub fn init(gpa: Allocator, bytes: []const u8) !Handle {
        var owned = std.heap.ArenaAllocator.init(gpa);
        errdefer owned.deinit();
        const setup = try decodeJson(Setup, owned.allocator(), bytes);
        if (setup.v != wire_version) return error.UnsupportedVersion;
        if (setup.options.bindings.len + setup.options.external.len > 128) return error.InvalidLength;
        return .{ .gpa = gpa, .owned = owned, .setup = setup };
    }

    pub fn deinit(self: *Handle) void {
        if (self.machine) |m| m.destroy(self.gpa);
        self.gpa.free(self.output);
        self.gpa.free(self.image);
        self.owned.deinit();
        self.* = undefined;
    }

    pub fn step(self: *Handle, bytes: []const u8, format: Format) !void {
        if (bytes.len == 0 or bytes.len > max_input) return error.InvalidLength;
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        defer arena.deinit();
        const input = switch (format) {
            .json => try decodeJson(Input, arena.allocator(), bytes),
            .cbor => try cbor.decode(Input, arena.allocator(), bytes),
        };
        if (input.v != wire_version) return error.UnsupportedVersion;
        switch (input.event.data) {
            .resume_pending => return error.InvalidEvent,
            .tools_changed => |tools| try checkTools(self.setup.options.tools, tools),
            .configure => |change| {
                try checkTools(self.setup.options.tools, change.tools);
            },
            else => {},
        }
        try self.apply(input.event, self.image, format, false);
    }

    pub fn restore(self: *Handle, bytes: []const u8, format: Format) !void {
        if (self.image.len != 0) return error.AlreadyStarted;
        if (bytes.len == 0 or bytes.len > max_image) return error.InvalidLength;
        try self.apply(.{ .now_ms = 0, .data = .resume_pending }, bytes, format, true);
    }

    fn apply(self: *Handle, event: core.Event, image: []const u8, format: Format, restart: bool) !void {
        if (self.busy) return error.Busy;
        self.busy = true;
        defer self.busy = false;
        const gpa = self.gpa;
        var arena = std.heap.ArenaAllocator.init(gpa);
        defer arena.deinit();
        const scratch = arena.allocator();
        var j = Journal.init(self.setup.id);
        defer j.deinit(gpa);
        var t = if (image.len == 0) core.Thread.initWithOptions(gpa, self.setup.id, self.setup.options) else try load(gpa, scratch, &j, self.setup, image, restart);
        defer t.deinit();
        // Transfer only the process-local execution cache. A failed
        // transition can reconstruct it from the previous durable cursor.
        if (!restart) {
            t.machine = self.machine;
            self.machine = null;
        }
        var incoming = event;
        if (restart) incoming.now_ms = t.now_ms;
        const effects = try j.step(&t, incoming, .none);
        const batch: Batch = .{ .status = t.status(), .turn = t.turn, .effects = try projectEffects(scratch, effects), .reconcile = switch (t.phase) {
            .uncertain, .resolving_mutation => t.pending(),
            else => null,
        } };
        const next = try save(gpa, scratch, &j, &t);
        errdefer gpa.free(next);
        const out = switch (format) {
            .json => try std.json.Stringify.valueAlloc(gpa, batch, .{ .emit_nonportable_numbers_as_strings = true }),
            .cbor => try cbor.encode(gpa, batch),
        };
        errdefer gpa.free(out);
        if (out.len > max_image) return error.OutputLimit;
        gpa.free(self.output);
        gpa.free(self.image);
        self.output = out;
        self.image = next;
        if (self.machine) |m| m.destroy(gpa);
        self.machine = t.machine;
        t.machine = null;
        self.status = t.status();
        self.turn = t.turn;
    }
};

test "borrowed inputs, transactional failures and restored attempts" {
    const t = std.testing;
    const config = "{\"v\":6,\"id\":7}";
    var h = try Handle.init(t.allocator, config);
    defer h.deinit();
    const input = try t.allocator.dupe(u8, "{\"v\":6,\"event\":{\"now_ms\":1,\"data\":{\"input\":{\"id\":1,\"text\":\"task\"}}}}");
    defer t.allocator.free(input);
    try h.step(input, .json);
    @memset(input, 0);
    const saved = h.image.ptr;
    try t.expectError(error.UnsupportedVersion, h.step("{\"v\":9,\"event\":{\"now_ms\":2,\"data\":{\"cancel\":1}}}", .json));
    try t.expect(saved == h.image.ptr);
    var restored = try Handle.init(t.allocator, config);
    defer restored.deinit();
    try restored.restore(h.image, .cbor);
    var arena = std.heap.ArenaAllocator.init(t.allocator);
    defer arena.deinit();
    const batch = try cbor.decode(Batch, arena.allocator(), restored.output);
    try t.expectEqual(2, batch.effects[0].request_model.ticket.attempt);
    try t.expectEqualStrings("task", batch.effects[0].request_model.messages[0].user.text);
    const cancel = try cbor.encode(t.allocator, Input{ .v = wire_version, .event = .{ .now_ms = 2, .data = .{ .cancel = @fromBackingInt(1) } } });
    defer t.allocator.free(cancel);
    try t.expectEqualSlices(u8, "\x82\x06\x82\x02\x82\x08\x01", cancel);
    try restored.step(cancel, .cbor);
    try t.expectEqual(.idle, restored.status);
}

fn faultTransition(gpa: Allocator) !void {
    var handle = try Handle.init(gpa, "{\"v\":6,\"id\":33}");
    defer handle.deinit();
    try handle.step(
        \\{"v":6,"event":{"now_ms":1,"data":{"input":{"id":1,"text":"inspect"}}}}
    , .json);
    const old_output = handle.output;
    const old_image = handle.image;
    const digest = hash(old_image);
    const request =
        \\{"v":6,"event":{"now_ms":2,"data":{"response":{"ticket":{"thread":33,"turn":1,"operation":1,"attempt":1},"value":{"text":"done","usage":{"input":22,"output":1}}}}}}
    ;
    handle.step(request, .json) catch |err| {
        try std.testing.expect(!handle.busy);
        try std.testing.expectEqual(.running, handle.status);
        try std.testing.expect(old_output.ptr == handle.output.ptr and old_image.ptr == handle.image.ptr);
        try std.testing.expectEqualSlices(u8, &digest, &hash(handle.image));
        return err;
    };
    try std.testing.expectEqual(.idle, handle.status);
}

test "allocation failures leave the previous embedded batch and snapshot intact" {
    try std.testing.checkAllAllocationFailures(std.testing.allocator, faultTransition, .{});
}

test "fuzz the event boundary without advancing rejected packets" {
    try std.testing.fuzz({}, struct {
        fn run(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [1024]u8 = undefined;
            const bytes = buf[0..smith.slice(&buf)];
            for ([_]Format{ .json, .cbor }) |format| {
                var h = try Handle.init(gpa, "{\"v\":6,\"id\":11}");
                defer h.deinit();
                h.step(bytes, format) catch {
                    try std.testing.expect(h.turn == 0 and h.image.len == 0 and h.output.len == 0);
                };
            }
        }
    }.run, .{});
}
