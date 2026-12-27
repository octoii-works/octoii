//! RFC-0006 JSON-only transactional embedding boundary for C and Wasm.
//! Exchanges incremental load/commit JSONL batches, optional rebuildable JSON
//! checkpoints, and dedicated bounded binary blob buffers. No CBOR.
const std = @import("std");
const ids = @import("ids.zig");
const ev = @import("events.zig");
const core = @import("thread.zig");
const model_mod = @import("model.zig");
const blobs_mod = @import("blobs.zig");
const Allocator = std.mem.Allocator;

pub const abi_version: u32 = 2;
pub const wire_version: u32 = 1;
pub const journal_version: u32 = ev.journal_version;
pub const max_input: usize = 8 * 1024 * 1024;
pub const max_output: usize = 9 * 1024 * 1024;

pub const Setup = struct {
    v: u8,
    threadId: core.ThreadId,
    model: model_mod.Model = .{},
    workspace: ?core.ToolSet = .{},
    durable: bool = false,
    seed: u32 = 1,
    beforeToolCall: core.HookScope = .none,
    afterToolCall: core.HookScope = .none,
    tools: core.ToolSet = .{},
    external: []const []const u8 = &.{},
    bindings: []const @import("registry.zig").Binding = &.{},
};

pub const StepInput = struct {
    v: u8,
    delivery: core.Delivery,
};

pub const RestoreInput = struct {
    v: u8,
    checkpoint: ?[]const u8 = null,
    checkpointPrefix: ?ids.HexDigest = null,
    batches: []const []const u8 = &.{},
};

pub const BatchOutput = struct {
    v: u8 = wire_version,
    status: core.Status,
    turn: ids.DecimalU64,
    seq: ids.DecimalU64,
    effects: []const core.Effect,
    reconcile: ?core.Invocation = null,
};

/// Project provider-specific fields on a scratch copy so incompatible signatures
/// and encrypted reasoning never leak across providers.
pub fn projectEffects(arena: Allocator, effects: []const core.Effect) ![]const core.Effect {
    var batch: ?[]core.Effect = null;
    for (effects, 0..) |effect, i| {
        if (effect != .model) continue;
        const m = effect.model.model;
        const identity = m.bindingIdentity();
        if (batch == null) batch = try arena.dupe(core.Effect, effects);
        const messages = try arena.dupe(core.Message, effect.model.messages);
        for (messages) |*message| switch (message.*) {
            .reply => |reply| {
                if (!std.mem.eql(u8, &reply.binding, &identity))
                    message.* = .{ .assistant = reply.text };
            },
            .call => |*call| {
                if (call.origin) |origin| {
                    if (!std.mem.eql(u8, &origin.binding, &identity)) call.origin = null;
                }
            },
            .result => |*result| {
                if (!m.capabilities.image_input and result.value.image != null) {
                    result.value.image = null;
                    result.value.truncated = true;
                    if (result.value.text.len == 0) result.value.text = "ImageInputUnsupported";
                }
            },
            else => {},
        };
        batch.?[i].model.messages = messages;
    }
    return batch orelse effects;
}

fn decodeJson(comptime T: type, a: Allocator, bytes: []const u8) !T {
    if (bytes.len == 0 or bytes.len > max_input) return error.InvalidLength;
    if (!std.unicode.utf8ValidateSlice(bytes)) return error.InvalidEvent;
    var scanner = std.json.Scanner.initCompleteInput(a, bytes);
    defer scanner.deinit();
    var n: usize = 0;
    while (try scanner.next() != .end_of_document) {
        n += 1;
        if (n > 131072 or scanner.stackHeight() > 48) return error.InvalidLength;
    }
    return std.json.parseFromSliceLeaky(T, a, bytes, .{
        .allocate = .alloc_always,
        .duplicate_field_behavior = .@"error",
    });
}

pub const EmittedBlob = struct {
    digest_hex: [64]u8,
    bytes: []u8,
};

pub const Handle = struct {
    gpa: Allocator,
    owned: std.heap.ArenaAllocator,
    setup: Setup,
    thread: core.Thread,
    output: []u8 = "",
    checkpoint_buf: []u8 = "",
    emitted_blobs: std.ArrayList(EmittedBlob) = .empty,
    started: bool = false,
    busy: bool = false,
    pending_output: ?PendingOutput = null,

    pub const View = struct { status: core.Status, turn: u64, seq: u64 };
    const PendingOutput = struct {
        prior: View,
        input: ids.Digest,
        arena: std.heap.ArenaAllocator,
        effects: []const core.Effect,
    };

    pub fn view(self: *const Handle) View {
        if (self.pending_output) |pending| return pending.prior;
        return .{ .status = self.thread.status(), .turn = self.thread.turn, .seq = self.thread.committed_seq };
    }

    pub fn init(gpa: Allocator, bytes: []const u8) !Handle {
        var owned = std.heap.ArenaAllocator.init(gpa);
        errdefer owned.deinit();
        const setup = try decodeJson(Setup, owned.allocator(), bytes);
        if (setup.v != wire_version) return error.UnsupportedVersion;
        if (setup.bindings.len + setup.external.len > 128) return error.InvalidLength;
        const opts: core.Options = .{
            .model = setup.model,
            .workspace = setup.workspace,
            .durable = setup.durable,
            .seed = setup.seed,
            .before_tool_call = setup.beforeToolCall,
            .after_tool_call = setup.afterToolCall,
            .tools = setup.tools,
            .external = setup.external,
            .bindings = setup.bindings,
        };
        const thread = try core.Thread.initWithOptions(gpa, setup.threadId, opts);
        return .{
            .gpa = gpa,
            .owned = owned,
            .setup = setup,
            .thread = thread,
        };
    }

    pub fn deinit(self: *Handle) void {
        self.clearEmittedBlobs();
        self.emitted_blobs.deinit(self.gpa);
        self.thread.deinit();
        if (self.pending_output) |*pending| pending.arena.deinit();
        if (self.output.len != 0) self.gpa.free(self.output);
        if (self.checkpoint_buf.len != 0) self.gpa.free(self.checkpoint_buf);
        self.owned.deinit();
        self.* = undefined;
    }

    fn clearEmittedBlobs(self: *Handle) void {
        for (self.emitted_blobs.items) |b| self.gpa.free(b.bytes);
        self.emitted_blobs.clearRetainingCapacity();
    }

    pub fn putBlob(self: *Handle, bytes: []const u8) ![64]u8 {
        if (self.busy or self.pending_output != null) return error.Busy;
        const ref = try self.thread.blob_store.put(self.gpa, bytes);
        return ids.formatDigest(ref.digest);
    }

    pub fn exportCheckpoint(self: *Handle) !void {
        if (self.busy or self.pending_output != null) return error.Busy;
        const json_bytes = try self.thread.exportCheckpoint(self.gpa);
        if (self.checkpoint_buf.len != 0) self.gpa.free(self.checkpoint_buf);
        self.checkpoint_buf = json_bytes;
    }

    pub fn step(self: *Handle, bytes: []const u8) !void {
        if (self.busy) return error.Busy;
        self.busy = true;
        defer self.busy = false;

        if (bytes.len == 0 or bytes.len > max_input) return error.InvalidLength;
        var digest: ids.Digest = undefined;
        std.crypto.hash.Blake3.hash(bytes, &digest, .{});
        if (self.pending_output) |pending| {
            if (!std.mem.eql(u8, &pending.input, &digest)) return error.Busy;
            return self.flushOutput();
        }
        const prior = self.view();
        var arena = std.heap.ArenaAllocator.init(self.gpa);
        var moved = false;
        defer if (!moved) arena.deinit();
        const input = try decodeJson(StepInput, arena.allocator(), bytes);
        if (input.v != wire_version) return error.UnsupportedVersion;
        const effects = try self.thread.step(input.delivery);
        self.started = true;
        self.pending_output = .{ .prior = prior, .input = digest, .arena = arena, .effects = effects };
        moved = true;
        try self.flushOutput();
    }

    /// Retry serialization without feeding the accepted event to the VM again.
    fn flushOutput(self: *Handle) !void {
        var scratch = std.heap.ArenaAllocator.init(self.gpa);
        defer scratch.deinit();
        const pending = &self.pending_output.?;
        try self.publishBatch(scratch.allocator(), pending.effects);
        pending.arena.deinit();
        self.pending_output = null;
    }

    pub fn restore(self: *Handle, bytes: []const u8) !void {
        if (self.busy) return error.Busy;
        if (self.started or self.thread.applied_seq != 0) return error.AlreadyStarted;
        self.busy = true;
        defer self.busy = false;

        var arena = std.heap.ArenaAllocator.init(self.gpa);
        defer arena.deinit();
        const scratch = arena.allocator();

        const req = try decodeJson(RestoreInput, scratch, bytes);
        if (req.v != wire_version) return error.UnsupportedVersion;

        // Build candidate Thread so failure leaves the handle untouched!
        const opts: core.Options = .{
            .model = self.setup.model,
            .workspace = self.setup.workspace,
            .durable = self.setup.durable,
            .seed = self.setup.seed,
            .before_tool_call = self.setup.beforeToolCall,
            .after_tool_call = self.setup.afterToolCall,
            .tools = self.setup.tools,
            .external = self.setup.external,
            .bindings = self.setup.bindings,
        };
        var candidate = try core.Thread.initWithOptions(self.gpa, self.setup.threadId, opts);
        errdefer candidate.deinit();
        // Copy any pre-loaded blobs into candidate.
        var bit = self.thread.blob_store.blobs.iterator();
        while (bit.next()) |entry| {
            _ = try candidate.blob_store.put(self.gpa, entry.value_ptr.bytes);
        }

        var loaded_cp = false;
        // The host must pin the prefix independently from the cached bytes.
        if (req.checkpoint != null and req.checkpointPrefix != null) {
            const cp_json = req.checkpoint.?;
            if (ev.Checkpoint.decode(scratch, cp_json, self.setup.threadId)) |cp| {
                if (std.mem.eql(u8, &cp.prefixDigest.bytes, &req.checkpointPrefix.?.bytes)) candidate.loadCheckpoint(cp) catch |err| switch (err) {
                    error.OutOfMemory => return error.OutOfMemory,
                    else => {
                        // Discard invalid/mismatched checkpoint if batches cover from Seq 1.
                        candidate.deinit();
                        candidate = try core.Thread.initWithOptions(self.gpa, self.setup.threadId, opts);
                        var bit2 = self.thread.blob_store.blobs.iterator();
                        while (bit2.next()) |entry| _ = try candidate.blob_store.put(self.gpa, entry.value_ptr.bytes);
                    },
                };
                loaded_cp = candidate.applied_seq != 0;
            } else |err| switch (err) {
                error.OutOfMemory => return error.OutOfMemory,
                else => {
                    if (req.batches.len == 0) return error.Corrupt;
                },
            }
        }

        for (req.batches) |line| {
            const batch = try ev.decodeBatch(scratch, line);
            if (batch.endSeq.value <= candidate.applied_seq) continue;
            if (batch.expectedSeq.value != candidate.applied_seq or !std.mem.eql(u8, &batch.previous.bytes, &candidate.prefix_digest)) return error.InvalidSequence;
            for (batch.events) |event| {
                try candidate.apply(event);
            }
            candidate.committed_seq = batch.endSeq.value;
            candidate.prefix_digest = ev.advancePrefixDigest(candidate.prefix_digest, batch.digest.bytes);
        }
        if (!loaded_cp and req.batches.len == 0 and req.checkpoint != null) return error.Corrupt;
        try candidate.markRestored();
        const effects = try candidate.resumePending();

        // Serialize batch output BEFORE replacing live handle state!
        const out_bytes = try self.encodeBatch(scratch, &candidate, effects);
        errdefer self.gpa.free(out_bytes);

        var next_blobs: std.ArrayList(EmittedBlob) = .empty;
        errdefer {
            for (next_blobs.items) |b| self.gpa.free(b.bytes);
            next_blobs.deinit(self.gpa);
        }
        try collectCommitBlobs(self.gpa, effects, &next_blobs);

        self.thread.deinit();
        self.thread = candidate;
        if (self.output.len != 0) self.gpa.free(self.output);
        self.output = out_bytes;
        self.clearEmittedBlobs();
        self.emitted_blobs.deinit(self.gpa);
        self.emitted_blobs = next_blobs;
        self.started = true;
    }

    fn publishBatch(self: *Handle, scratch: Allocator, effects: []const core.Effect) !void {
        const out_bytes = try self.encodeBatch(scratch, &self.thread, effects);
        errdefer self.gpa.free(out_bytes);
        var next_blobs: std.ArrayList(EmittedBlob) = .empty;
        errdefer {
            for (next_blobs.items) |b| self.gpa.free(b.bytes);
            next_blobs.deinit(self.gpa);
        }
        try collectCommitBlobs(self.gpa, effects, &next_blobs);
        if (self.output.len != 0) self.gpa.free(self.output);
        self.output = out_bytes;
        self.clearEmittedBlobs();
        self.emitted_blobs.deinit(self.gpa);
        self.emitted_blobs = next_blobs;
    }

    fn encodeBatch(self: *Handle, scratch: Allocator, t: *const core.Thread, effects: []const core.Effect) ![]u8 {
        const projected = try projectEffects(scratch, effects);
        // Strip inline binary blob bytes from JSON commit effect; host reads them via octoii_blob_data!
        const wire_effects = try scratch.dupe(core.Effect, projected);
        for (wire_effects) |*eff| {
            if (eff.* == .commit) {
                eff.commit.blobs = &.{};
            }
        }
        const batch: BatchOutput = .{
            .status = t.status(),
            .turn = .{ .value = t.turn },
            .seq = .{ .value = t.committed_seq },
            .effects = wire_effects,
            .reconcile = switch (t.phase) {
                .uncertain, .resolving_mutation => t.pending(),
                else => null,
            },
        };
        const out = try std.json.Stringify.valueAlloc(self.gpa, batch, .{ .emit_null_optional_fields = false });
        errdefer self.gpa.free(out);
        if (out.len > max_output) return error.OutputLimit;
        return out;
    }
};

fn collectCommitBlobs(gpa: Allocator, effects: []const core.Effect, out: *std.ArrayList(EmittedBlob)) !void {
    for (effects) |eff| {
        if (eff != .commit) continue;
        for (eff.commit.blobs) |b| {
            const copy = try gpa.dupe(u8, b.bytes);
            errdefer gpa.free(copy);
            try out.append(gpa, .{
                .digest_hex = ids.formatDigest(b.digest),
                .bytes = copy,
            });
        }
    }
}

const testing = std.testing;

test "JSON-only incremental commit, checkpoint export and full-fold restore" {
    const gpa = testing.allocator;
    const setup =
        \\{"v":1,"threadId":"00000000000000000000000000000007","durable":true,"beforeToolCall":"mutations"}
    ;
    var h = try Handle.init(gpa, setup);
    defer h.deinit();

    // 1. Prompt emits incremental commit Effect.
    const prompt_json =
        \\{"v":1,"delivery":{"now_ms":1,"data":{"command":{"prompt":{"id":"1","text":"fix config"}}}}}
    ;
    const owned_prompt = try gpa.dupe(u8, prompt_json);
    defer gpa.free(owned_prompt);
    try h.step(owned_prompt);
    @memset(owned_prompt, 0);

    var arena = std.heap.ArenaAllocator.init(gpa);
    defer arena.deinit();
    const a = arena.allocator();
    const out1 = try std.json.parseFromSliceLeaky(BatchOutput, a, h.output, .{});
    try testing.expectEqual(1, out1.effects.len);
    const c1 = out1.effects[0].commit;
    const saved_batch1 = try gpa.dupe(u8, c1.jsonl);
    defer gpa.free(saved_batch1);

    // Confirm commit1 -> emits input_accepted + model request!
    const ack1 = try std.json.Stringify.valueAlloc(a, StepInput{
        .v = wire_version,
        .delivery = .{ .now_ms = 2, .data = .{ .result = .{ .committed = .{
            .ticket = c1.ticket,
            .expected_seq = c1.expected_seq,
            .end_seq = c1.end_seq,
            .digest = c1.digest,
        } } } },
    }, .{});
    try h.step(ack1);
    try testing.expectEqual(core.Status.running, h.thread.status());
    try testing.expectEqual(2, h.thread.committed_seq);

    // Export optional rebuildable checkpoint.json
    try h.exportCheckpoint();
    const cp_copy = try gpa.dupe(u8, h.checkpoint_buf);
    defer gpa.free(cp_copy);

    // Invalid wire version leaves borrowed output intact
    const saved_ptr = h.output.ptr;
    try testing.expectError(error.UnsupportedVersion, h.step("{\"v\":9,\"delivery\":{\"now_ms\":3,\"data\":{\"command\":{\"cancel\":\"1\"}}}}"));
    try testing.expect(saved_ptr == h.output.ptr);

    // Restore a fresh handle from incremental JSONL batch ONLY (no checkpoint!)
    var restored_full = try Handle.init(gpa, setup);
    defer restored_full.deinit();
    const restore_full_json = try std.json.Stringify.valueAlloc(a, RestoreInput{
        .v = wire_version,
        .batches = &.{saved_batch1},
    }, .{});
    try restored_full.restore(restore_full_json);
    const r_full = try std.json.parseFromSliceLeaky(BatchOutput, a, restored_full.output, .{});
    try testing.expectEqual(1, r_full.effects.len);
    try testing.expect(r_full.effects[0] == .commit); // Retry attempt commit

    // Restore another fresh handle from checkpoint.json + zero tail batches!
    var restored_cp = try Handle.init(gpa, setup);
    defer restored_cp.deinit();
    const restore_cp_json = try std.json.Stringify.valueAlloc(a, RestoreInput{
        .v = wire_version,
        .checkpoint = cp_copy,
        .checkpointPrefix = .{ .bytes = h.thread.prefix_digest },
    }, .{});
    try restored_cp.restore(restore_cp_json);
    try testing.expectEqual(restored_full.thread.committed_seq, restored_cp.thread.committed_seq);
    try testing.expectEqual(restored_full.thread.turn, restored_cp.thread.turn);
}

test "fuzz JSON embedding boundary without advancing rejected packets" {
    try testing.fuzz({}, struct {
        fn run(_: void, smith: *testing.Smith) !void {
            const gpa = testing.allocator;
            var buf: [1024]u8 = undefined;
            const bytes = buf[0..smith.slice(&buf)];
            var h = try Handle.init(gpa, "{\"v\":1,\"threadId\":\"0000000000000000000000000000000b\"}");
            defer h.deinit();
            h.step(bytes) catch {
                try testing.expect(h.thread.turn == 0 and h.output.len == 0);
            };
        }
    }.run, .{});
}

test "output allocation failure preserves the ABI view and re-encodes the exact delivery only" {
    const setup = "{\"v\":1,\"threadId\":\"00000000000000000000000000000007\",\"durable\":true}";
    const prompt = "{\"v\":1,\"delivery\":{\"now_ms\":1,\"data\":{\"command\":{\"prompt\":{\"id\":\"1\",\"text\":\"hello\"}}}}}";
    const ack_index = blk: {
        var counter = testing.FailingAllocator.init(testing.allocator, .{});
        var h = try Handle.init(counter.allocator(), setup);
        defer h.deinit();
        try h.step(prompt);
        break :blk counter.alloc_index - 1;
    };
    var allocator = testing.FailingAllocator.init(testing.allocator, .{ .fail_index = ack_index });
    var h = try Handle.init(allocator.allocator(), setup);
    defer h.deinit();
    try testing.expectError(error.OutOfMemory, h.step(prompt));
    try testing.expect(h.pending_output != null);
    try testing.expectEqual(core.Status.idle, h.view().status);
    try testing.expectEqual(0, h.output.len);
    try testing.expectError(error.Busy, h.exportCheckpoint());
    try testing.expectError(error.Busy, h.step("{}"));
    allocator.fail_index = std.math.maxInt(usize);
    try h.step(prompt);
    try testing.expect(h.pending_output == null);
    const parsed = try std.json.parseFromSlice(BatchOutput, testing.allocator, h.output, .{});
    defer parsed.deinit();
    try testing.expectEqual(1, parsed.value.effects.len);
    const c = parsed.value.effects[0].commit;
    try testing.expectEqual(0, c.expected_seq);
    try testing.expectEqual(2, c.end_seq);
    try testing.expectEqual(0, h.thread.receipts.items.len);
}
