//! Project committed state into a cache and reconstruct a fresh candidate.
//! Journal ancestry and durable publication belong to the store driver.
const std = @import("std");
const Thread = @import("thread.zig").Thread;
const ev = @import("events.zig");
const model_mod = @import("model.zig");
const Allocator = std.mem.Allocator;
const Action = ev.Action;
const Message = ev.Message;
const owned = @import("owned.zig");
const blobs_mod = @import("blobs.zig");
const Script = @import("script.zig").Script;
const Slot = @import("thread.zig").Slot;
const Checkpoint = ev.Checkpoint;
const Receipt = ev.Receipt;

pub fn encode(self: *const Thread, gpa: Allocator, cut: usize) ![]u8 {
    if (self.pending_commit != null) return error.PendingCommit;
    if (self.staged.items.len != 0) return error.UncommittedState;
    if (cut > self.history.items.len or cut < self.history_ids.count) return error.InvalidWindow;
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const a = scratch.allocator();
    if (self.locations.items.len != self.history.items.len) return error.UncommittedState;

    var inherited_list: std.ArrayList(ev.Checkpoint.InheritedEntry) = .empty;
    var it = self.inherited.iterator();
    while (it.next()) |kv| {
        if (kv.key_ptr.* <= cut and std.mem.findScalar(usize, self.context_state.pins, kv.key_ptr.*) == null) continue;
        try inherited_list.append(a, .{ .seq = self.history_ids.absolute(kv.key_ptr.*), .source = kv.value_ptr.* });
    }
    var retained: std.ArrayList(Receipt) = .empty;
    for (self.receipts.items[0..self.consumed]) |r| {
        if (r.position != 0 and r.position <= cut and std.mem.findScalar(usize, self.context_state.pins, r.position) == null) continue;
        var saved = r;
        saved.position = self.history_ids.absolute(r.position);
        try retained.append(a, saved);
    }
    const consumed = retained.items.len;
    try retained.appendSlice(a, self.receipts.items[self.consumed..]);
    const pins = if (cut == 0) &.{} else self.context_state.pins;
    const suffix = self.history.items[cut..];
    var win_msgs: std.ArrayList(Message) = .empty;
    const locations = try a.alloc(ev.Location, pins.len + suffix.len);
    for (0..pins.len + suffix.len) |i| {
        locations[i] = self.locations.items[if (i < pins.len) pins[i] - 1 else cut + i - pins.len];
        const m = if (i < pins.len) self.history.items[pins[i] - 1] else suffix[i - pins.len];
        var stripped = m;
        if (stripped == .result and stripped.result.value.image != null) {
            const img = stripped.result.value.image.?;
            stripped.result.value.image_ref = .{
                .format = img.format,
                .width = img.width,
                .height = img.height,
                .digest = .{ .bytes = try blobs_mod.digest(img.data) },
            };
            stripped.result.value.image = null;
        }
        try win_msgs.append(a, stripped);
    }
    var parallel_list: std.ArrayList(ev.ScriptSlotRecord) = .empty;
    for (self.parallel) |slot| {
        var res = slot.result;
        if (res) |*r| if (r.image) |img| {
            r.image_ref = .{
                .format = img.format,
                .width = img.width,
                .height = img.height,
                .digest = .{ .bytes = try blobs_mod.digest(img.data) },
            };
            r.image = null;
        };
        try parallel_list.append(a, .{
            .result_seq = slot.result_seq,
            .ticket = slot.ticket,
            .action = slot.action,
            .stage = switch (slot.stage) {
                .hook => .hook,
                .tool => .tool,
                .after => .after,
                .done => .done,
            },
            .result = res,
            .pending = slot.pending,
        });
    }
    var actual_stripped = self.actual;
    if (actual_stripped) |*r| if (r.image) |img| {
        r.image_ref = .{
            .format = img.format,
            .width = img.width,
            .height = img.height,
            .digest = .{ .bytes = try blobs_mod.digest(img.data) },
        };
        r.image = null;
    };

    const saved_pins = try a.alloc(usize, self.context_state.pins.len);
    for (self.context_state.pins, saved_pins) |pin, *dest| dest.* = self.history_ids.absolute(pin);
    var cp: Checkpoint = .{
        .threadId = self.id,
        .endSeq = .{ .value = self.committed_seq },
        .prefixDigest = .{ .bytes = self.prefix_digest },
        .nowMs = .{ .value = self.now_ms },
        .maxInputId = .{ .value = self.max_input_id },
        .turn = .{ .value = self.turn },
        .operation = .{ .value = self.operation },
        .attempt = self.attempt,
        .configRevision = .{ .value = self.config_revision },
        .phase = self.phase,
        .cancelling = self.cancelling,
        .model = self.active_model,
        .nextModel = self.next_model,
        .tools = self.active_tools,
        .retry = self.retry,
        .historyBoundary = self.history_ids.boundary,
        .throughSeq = .{ .value = self.covered_event },
        .throughPosition = self.history_ids.end(self.context_state.through_seq),
        .locations = locations,
        .responseSeq = .{ .value = self.response_seq },
        .pins = saved_pins,
        .summary = self.context_state.summary,
        .guard = self.context_state.guard,
        .instructionRevision = self.context_state.instruction_revision,
        .measurement = if (self.context_state.measurement) |m| .{
            .basis = .{ .value = m.basis },
            .inputEnd = self.history_ids.end(m.input_end),
            .tokens = m.tokens,
            .assistant = m.assistant,
            .calls = m.calls,
        } else null,
        .consumed = consumed,
        .omittedThrough = self.history_ids.end(cut),
        .messages = win_msgs.items,
        .inherited = inherited_list.items,
        .receipts = retained.items,
        .queuedIds = self.queued_ids.items,
        .actions = self.actions,
        .origins = self.origins,
        .nextAction = self.next,
        .parallel = parallel_list.items,
        .actual = actual_stripped,
        .shellLogs = self.shell_logs.items,
        .expectedFileDigest = if (self.expected_file_digest) |d| .{ .bytes = d } else null,
    };
    if (self.script) |s| {
        const irefs = try a.alloc(ev.ImageRef, s.images.len);
        for (s.images, irefs) |img, *dst| {
            dst.* = .{
                .format = img.format,
                .width = img.width,
                .height = img.height,
                .digest = .{ .bytes = try blobs_mod.digest(img.data) },
            };
        }
        cp.script = .{
            .parent = s.parent,
            .input = s.input,
            .entries = s.entries.items,
            .cursor = s.cursor,
            .pending = s.pending,
            .images = irefs,
        };
    }
    return cp.encode(gpa);
}

/// Load a validated JSON Checkpoint cache before folding any remaining tail batches.
pub fn load(self: *Thread, cp: Checkpoint) !void {
    if (self.applied_seq != 0) return error.AlreadyStarted;
    if (cp.threadId != self.id) return error.WrongThread;
    var arena = std.heap.ArenaAllocator.init(self.gpa);
    errdefer arena.deinit();
    const a = arena.allocator();

    self.committed_seq = cp.endSeq.value;
    self.applied_seq = cp.endSeq.value;
    self.prefix_digest = cp.prefixDigest.bytes;
    self.now_ms = cp.nowMs.value;
    self.max_input_id = cp.maxInputId.value;
    self.turn = cp.turn.value;
    self.operation = cp.operation.value;
    self.attempt = cp.attempt;
    self.config_revision = cp.configRevision.value;
    self.phase = cp.phase;
    self.cancelling = cp.cancelling;
    self.active_model = try cp.model.copy(self.model_arena.allocator());
    self.next_model = if (cp.nextModel) |m| try m.copy(self.model_arena.allocator()) else null;
    self.active_tools = cp.tools;
    self.retry = cp.retry;
    if (cp.consumed > cp.receipts.len or cp.throughPosition > 262143 or cp.pins.len > 2) return error.Corrupt;
    if (cp.omittedThrough != 0 and cp.omittedThrough != cp.throughPosition) return error.Corrupt;
    self.history_ids = try ev.HistoryIds.init(cp.historyBoundary, cp.omittedThrough, if (cp.omittedThrough == 0) &.{} else cp.pins, cp.messages.len);
    self.context_state.through_seq = try self.history_ids.localEnd(cp.throughPosition);
    if (self.context_state.through_seq > cp.messages.len) return error.Corrupt;
    self.covered_event = cp.throughSeq.value;
    self.response_seq = cp.responseSeq.value;
    const pins = try a.alloc(usize, cp.pins.len);
    for (cp.pins, pins) |pin, *local| local.* = try self.history_ids.local(pin);
    self.context_state.pins = pins;
    self.context_state.summary = try a.dupe(u8, cp.summary);
    self.context_state.guard = cp.guard;
    self.context_state.instruction_revision = cp.instructionRevision;
    self.context_state.measurement = if (cp.measurement) |m| .{
        .basis = m.basis.value,
        .input_end = try self.history_ids.localEnd(m.inputEnd),
        .tokens = m.tokens,
        .assistant = m.assistant,
        .calls = m.calls,
    } else null;
    self.consumed = cp.consumed;
    self.expected_file_digest = if (cp.expectedFileDigest) |d| d.bytes else null;

    for (cp.receipts) |r| {
        const pos = try self.history_ids.local(r.position);
        try self.receipts.ensureUnusedCapacity(self.gpa, 1);
        const txt = try self.gpa.dupe(u8, r.input.text);
        self.receipts.appendAssumeCapacity(.{
            .input = .{ .id = r.input.id, .text = txt, .pipe_offset = r.input.pipe_offset },
            .turn = r.turn,
            .seq = r.seq,
            .position = pos,
        });
    }
    for (cp.queuedIds) |qid| try self.queued_ids.append(self.gpa, qid);
    if (cp.locations.len != cp.messages.len) return error.Corrupt;
    try self.history.ensureTotalCapacity(self.gpa, cp.messages.len);
    for (cp.messages) |msg| self.history.appendAssumeCapacity(try owned.cloneMessage(self, a, msg));
    try self.locations.appendSlice(self.gpa, cp.locations);
    for (cp.inherited) |ih| try self.inherited.put(self.gpa, try self.history_ids.local(ih.seq), ih.source);
    const actions = try a.alloc(Action, cp.actions.len);
    for (cp.actions, actions) |src, *dst| dst.* = try owned.copyAction(a, src);
    self.actions = actions;
    const origins = try a.alloc(model_mod.Origin, cp.origins.len);
    for (cp.origins, origins) |src, *dst| dst.* = try src.copy(a);
    self.origins = origins;
    self.next = cp.nextAction;
    if (cp.parallel.len > 0) {
        const slots = try a.alloc(Slot, cp.parallel.len);
        for (cp.parallel, slots) |src, *dst| {
            dst.* = .{
                .ticket = src.ticket,
                .result_seq = src.result_seq,
                .action = try owned.copyAction(a, src.action),
                .stage = switch (src.stage) {
                    .hook => .hook,
                    .tool => .tool,
                    .after => .after,
                    .done => .done,
                },
                .result = if (src.result) |r| try owned.hydrateSlotResult(self, a, r) else null,
                .pending = if (src.pending) |p| .{
                    .id = p.id,
                    .name = try a.dupe(u8, p.name),
                    .args = try a.dupe(u8, p.args),
                    .action = try owned.copyAction(a, p.action),
                } else null,
            };
        }
        self.parallel = slots;
    }
    if (cp.actual) |r| {
        self.actual = try owned.copyStoredResult(self, r);
    }
    if (cp.script) |sc| {
        const script = try a.create(Script);
        script.* = .{
            .parent = sc.parent,
            .input = try owned.copyScriptInput(a, sc.input),
            .cursor = sc.cursor,
        };
        for (sc.entries) |entry| {
            try script.entries.append(a, .{
                .id = entry.id,
                .name = try a.dupe(u8, entry.name),
                .args = try a.dupe(u8, entry.args),
                .settlement = try a.dupe(u8, entry.settlement),
            });
            script.bytes += entry.settlement.len;
        }
        if (sc.pending) |p| {
            script.pending = .{
                .id = p.id,
                .name = try a.dupe(u8, p.name),
                .args = try a.dupe(u8, p.args),
                .action = try owned.copyAction(a, p.action),
            };
        }
        if (sc.images.len > 0) {
            const imgs = try a.alloc(model_mod.Image, sc.images.len);
            for (sc.images, imgs) |iref, *dst| {
                const blob = self.blob_store.blobs.get(iref.digest.bytes) orelse return error.Corrupt;
                dst.* = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = try a.dupe(u8, blob.bytes) };
            }
            script.images = imgs;
        }
        self.script = script;
    }
    for (cp.shellLogs) |sl| try self.shell_logs.append(self.gpa, sl);
    try self.batches.append(self.gpa, arena);
}
