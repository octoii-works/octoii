//! Rebuild the committed conversation without replaying lifecycle events.
const std = @import("std");
const ids = @import("../ids.zig");
const storage = @import("../storage.zig");
const codec = storage.codec;
const wire = @import("../message/wire.zig");

const Index = struct {
    seen: std.AutoHashMapUnmanaged(ids.EntryId, void) = .empty,
    keys: std.StringHashMapUnmanaged(void) = .empty,
    limit: u64,

    fn check(self: *Index, gpa: std.mem.Allocator, row: storage.Entry) !void {
        if (@backingInt(row.id) >= self.limit or self.seen.count() >= codec.max_rows) return error.Corrupt;
        if ((try self.seen.getOrPut(gpa, row.id)).found_existing) return error.Corrupt;
        if (row.request_id) |key| if ((try self.keys.getOrPut(gpa, key)).found_existing) return error.Corrupt;
    }
};

fn locate(a: std.mem.Allocator, snapshot: storage.Snapshot, state: storage.State) !storage.Location {
    const base = snapshot.start;
    if (base.segment == 0 or base.segment > state.position.segment or base.offset > codec.max_segment or snapshot.segments.len != state.position.segment - base.segment + 1) return error.Corrupt;
    const pointer = state.compaction orelse {
        if (!std.meta.eql(base, storage.Location{})) return error.Corrupt;
        return .{};
    };
    if (pointer.before(base)) return error.Corrupt;
    const segment = snapshot.segments[pointer.segment - base.segment];
    const i: usize = @intCast(pointer.offset - if (pointer.segment == base.segment) base.offset else 0);
    if (i >= segment.len or (i != 0 and segment[i - 1] != '\n')) return error.Corrupt;
    const end = std.mem.findScalar(u8, segment[i..], '\n') orelse return error.Corrupt;
    const row = try codec.decodeLine(a, segment[i..][0..end]);
    if (row.data != .compaction) return error.Corrupt;
    const from = row.data.compaction.from;
    if (from.before(base) or pointer.before(from)) return error.Corrupt;
    return from;
}

pub fn load(thread: anytype, snapshot: storage.Snapshot) !?storage.Execution {
    const gpa = thread.gpa;
    var owner = std.heap.ArenaAllocator.init(gpa);
    defer owner.deinit();
    var state = try codec.decodeState(owner.allocator(), snapshot.state);
    try @import("../codemode/log.zig").restore(owner.allocator(), &state, snapshot.execution_log);
    if (state.id != thread.id) return error.WrongThread;
    thread.settings.config = state.config;
    try thread.settings.config.ownDisabled(thread.store.owners.items[0].allocator());
    if (state.config.model) |ref| thread.settings.config.model = try ref.clone(thread.store.owners.items[0].allocator());
    if (snapshot.code_store) |bytes| {
        if (state.code_store == null or bytes.len != state.code_store.?.size or !std.meta.eql(storage.Blob.of(bytes), state.code_store)) return error.Corrupt;
        try wire.checkJsonBounds(owner.allocator(), bytes, 8 * 1024 * 1024, 1024 * 1024);
        if (bytes[0] != '{') return error.Corrupt;
        thread.store.code_store = try thread.store.owners.items[0].allocator().dupe(u8, bytes);
    } else if (state.code_store != null) return error.Corrupt;
    const from = try locate(owner.allocator(), snapshot, state);
    const empty = state.position.segment == 1 and state.position.offset == 0 and state.config.revision != 0;
    var before_summary = state.compaction != null;
    var inherited = false;
    var first_owned: usize = 0;
    var index: Index = .{ .limit = state.next_id };
    defer index.seen.deinit(gpa);
    defer index.keys.deinit(gpa);

    var open: ?ids.EntryId = null;
    var baseline = false;
    // The current turn can start before the retained suffix. Only explicit
    // turn references on retained rows or execution may reopen that turn.
    var truncated = false;
    var calls: [32]@import("../message.zig").ToolCall = undefined;
    var declared: usize = 0;
    var paired: usize = 0;
    var total: usize = 0;
    for (snapshot.segments[from.segment - snapshot.start.segment ..], from.segment..) |raw, number| {
        const initial: u64 = if (number == snapshot.start.segment) snapshot.start.offset else 0;
        var offset: u64 = if (number == from.segment) from.offset else 0;
        const skip: usize = @intCast(offset - initial);
        if (raw.len > codec.max_segment - initial or skip > raw.len or (skip != 0 and raw[skip - 1] != '\n')) return error.Corrupt;
        const segment = raw[skip..];
        if (number == state.position.segment and segment.len + offset != state.position.offset) return error.Corrupt;
        if (segment.len == 0) {
            if (empty) continue;
            if (number != from.segment or number == state.position.segment or offset == 0) return error.Corrupt;
            continue;
        }
        if (segment[segment.len - 1] != '\n') return error.Corrupt;
        if (segment.len > codec.max_history - total) return error.HistoryLimit;
        total += segment.len;
        var arena = std.heap.ArenaAllocator.init(gpa);
        errdefer arena.deinit();
        var lines = std.mem.splitScalar(u8, segment[0 .. segment.len - 1], '\n');
        while (lines.next()) |line| {
            if (line.len == 0) return error.Corrupt;
            var row = try codec.decodeLine(arena.allocator(), line);
            row.location = .{ .segment = @intCast(number), .offset = offset };
            offset += line.len + 1;
            try index.check(gpa, row);
            switch (row.data) {
                .compaction => |c| {
                    if (!before_summary or paired != declared or row.location.before(c.from)) return error.Corrupt;
                    if (std.meta.eql(row.location, state.compaction.?)) {
                        before_summary = false;
                        try thread.store.context.insert(gpa, 0, try @import("../context.zig").wrap(arena.allocator(), c.summary));
                        // A new task can be published between the frozen end and this marker.
                        const items = thread.store.context.items;
                        if (items.len == 1 or items[items.len - 1] != .user) open = null;
                        truncated = open == null;
                    }
                },
                .message => |m| {
                    if (m == .system) {
                        if (before_summary) {
                            try thread.store.entries.append(gpa, row);
                            continue;
                        }
                        if ((open == null and !truncated) or declared != paired or baseline == (m.system.content != null)) return error.Corrupt;
                        if (!baseline and inherited) first_owned = thread.store.entries.items.len;
                        if (m.system.content) |instructions| if (!std.mem.eql(u8, instructions, thread.settings.instructions)) return error.BindingMismatch;
                        thread.caps.declared.apply(m.system);
                        try thread.caps.system.restore(arena.allocator(), thread.settings.instructions, m.system.sections);
                        baseline = true;
                    } else {
                        if (truncated) {
                            if (m == .tool_result) return error.Corrupt;
                            open = row.turn;
                            truncated = false;
                        } else if (!baseline and (before_summary or inherited or m == .assistant)) {
                            if (!before_summary) inherited = true;
                            open = row.turn;
                        } else if (open == null) {
                            if (m != .user or row.turn != row.id) return error.Corrupt;
                            open = row.id;
                        }
                        if (row.turn != open or (declared != paired and m != .tool_result)) return error.Corrupt;
                        if (m == .assistant) {
                            declared = 0;
                            paired = 0;
                            for (m.assistant.content) |part| if (part == .tool_call) {
                                const call = part.tool_call;
                                if (declared >= calls.len or @backingInt(call.id) >= state.next_id or
                                    (try index.seen.getOrPut(gpa, @fromBackingInt(@backingInt(call.id)))).found_existing) return error.Corrupt;
                                calls[declared] = call;
                                declared += 1;
                            };
                            switch (m.assistant.stop_reason) {
                                .stop, .refusal => if (declared != 0) return error.Corrupt,
                                .tool_calls => if (declared == 0) return error.Corrupt,
                                .length => return error.Corrupt,
                            }
                        } else if (m == .tool_result) {
                            if (paired >= declared or calls[paired].id != m.tool_result.call_id or
                                !std.mem.eql(u8, calls[paired].name, m.tool_result.name)) return error.Corrupt;
                            paired += 1;
                        }
                        try thread.store.context.append(gpa, m);
                    }
                },
                .turn_end => |end| {
                    if (truncated) {
                        open = end.turn;
                        truncated = false;
                    }
                    if (paired != declared or open != end.turn or (!baseline and !before_summary and end.status == .completed) or end.unprocessed.len > thread.store.context.items.len or
                        end.unprocessed.len > thread.store.entries.items.len) return error.Corrupt;
                    const tail = thread.store.entries.items[thread.store.entries.items.len - end.unprocessed.len ..];
                    for (end.unprocessed, tail) |id, pending| {
                        if (pending.id != id or id == open or pending.turn != open or pending.data != .message or
                            pending.data.message != .user) return error.Corrupt;
                    }
                    thread.store.context.items.len -= end.unprocessed.len;
                    open = null;
                },
                .usage => |u| {
                    if (truncated and !u.summary) {
                        open = row.turn;
                        truncated = false;
                    }
                    if ((!u.summary and (open == null or row.turn != open)) or u.ticket.attempt == 0 or
                        @backingInt(u.ticket.id) >= state.next_id) return error.Corrupt;
                },
            }
            try thread.store.entries.append(gpa, row);
        }
        try thread.store.owners.append(gpa, arena);
    }
    if (before_summary or (state.compaction == null and !baseline and !inherited and !empty)) return error.Corrupt;
    if (inherited and !baseline) {
        if (state.preparation == null) open = null;
        first_owned = thread.store.entries.items.len;
        while (first_owned > 0 and thread.store.entries.items[first_owned - 1].data == .usage) first_owned -= 1;
    }
    thread.caps.baseline = baseline;
    thread.store.compaction = state.compaction;
    thread.store.window_start = from;
    thread.store.history_bytes = total;
    thread.store.position = state.position;
    thread.store.sequence.next = state.next_id;
    if (state.compaction == null) {
        const totals = try @import("commit.zig").accumulate(.{}, thread.store.entries.items[first_owned..]);
        if (!std.meta.eql(totals, state.usage)) return error.Corrupt;
    }
    thread.store.usage = state.usage;
    thread.settings.control = state.control;
    if (truncated) {
        if (state.preparation) |prep| open = prep.turn;
        if (state.execution) |ex| open = ex.turn;
    }
    if (open) |turn| if (@backingInt(turn) >= state.next_id) return error.Corrupt;
    if (state.summary) |job| {
        if (job.reason != .standalone) {
            if (state.preparation == null or (job.reason == .overflow and !state.control.overflow)) return error.Corrupt;
        }
        if (job.reason != .standalone and !job.invalidated) {
            const expected = thread.summaryBinding();
            const frozen = job.binding;
            if (!@import("../context.zig").same(frozen.source, expected.source) or
                !std.mem.eql(u8, frozen.ref.provider, expected.ref.provider) or !std.mem.eql(u8, frozen.ref.id, expected.ref.id) or
                frozen.context_window != expected.context_window or frozen.max_output_tokens != expected.max_output_tokens or frozen.images != expected.images) return error.BindingMismatch;
        }
        if (paired != declared or job.count <= @as(usize, @intFromBool(state.compaction != null)) or job.count > thread.store.context.items.len or
            job.ticket.attempt == 0 or @backingInt(job.ticket.id) >= state.next_id or index.seen.contains(@fromBackingInt(@backingInt(job.ticket.id))) or
            !try @import("window.zig").validCut(thread, job)) return error.Corrupt;
        thread.phase = .{ .summarizing = .{ .job = job } };
        try index.seen.put(gpa, @fromBackingInt(@backingInt(job.ticket.id)), {});
    }
    if (state.preparation) |prep| {
        if (prep.turn != open or paired != declared or (!index.seen.contains(prep.turn) and state.compaction == null)) return error.Corrupt;
        if (state.summary) |job| if (job.reason == .standalone) {
            const last = @import("prepare.zig").cutoff(thread.history()) orelse return error.Corrupt;
            if (last != prep.turn or job.count >= thread.store.context.items.len or thread.store.context.items[thread.store.context.items.len - 1] != .user) return error.Corrupt;
        };
        if (thread.phase == .summarizing) {
            thread.phase.summarizing.turn = prep.turn;
        } else {
            thread.phase = .{ .preparing = .{ .turn = prep.turn } };
        }
        try restoreSteering(thread, &index, prep.steering, prep.turn);
    }
    if (state.summary != null or state.preparation != null) {
        if (state.preparation == null and open != null) return error.Corrupt;
        try thread.store.owners.append(gpa, owner);
        owner = std.heap.ArenaAllocator.init(gpa);
        return null;
    }
    if (state.execution) |ex| {
        if (!baseline) return error.Corrupt;
        var last = thread.store.entries.items.len;
        while (last > 0 and thread.store.entries.items[last - 1].data == .usage) last -= 1;
        if (last == 0 or ex.turn != open or ex.cutoff != thread.store.entries.items[last - 1].id or
            ex.ticket.attempt == 0 or ex.ticket.attempt - 1 > ex.retry_policy.max_retries or @backingInt(ex.ticket.id) >= state.next_id or
            index.seen.contains(@fromBackingInt(@backingInt(ex.ticket.id)))) return error.Corrupt;
        if (ex.retry_at != null and (ex.ticket.attempt < 2 or ex.tool != null or ex.reads != null)) return error.Corrupt;
        if (!ex.cancelling and (if (ex.source) |source| thread.settings.source == null or !std.mem.eql(u8, source, thread.settings.source.?) else thread.settings.source != null)) return error.BindingMismatch;
        const bound = if (ex.binding) |binding| thread.caps.catalog.binding != null and std.mem.eql(u8, binding, thread.caps.catalog.binding.?) else thread.caps.catalog.binding == null;
        if (ex.reads) |batch| {
            if (paired != 0 or declared < 2 or batch.slots.len > declared or ex.cancelling != batch.cancelling or ex.tool != null) return error.Corrupt;
            var live: usize = 0;
            for (calls[0..declared], 0..) |call, i| {
                const kind = std.meta.stringToEnum(@import("../tools.zig").Builtin, call.name) orelse return error.Corrupt;
                if (kind.replay() != .safe) return error.Corrupt;
                if (bound and thread.caps.catalog.find(call.name) == null) return error.BindingMismatch;
                if (i >= batch.slots.len) continue;
                switch (batch.slots[i]) {
                    .done => |r| if (r.call_id != call.id or !std.mem.eql(u8, r.name, call.name)) return error.Corrupt,
                    .open => |f| {
                        live += 1;
                        if (f.ticket.id != call.id or !std.mem.eql(u8, f.name, call.name) or f.ticket.attempt == 0 or
                            f.replay != .safe or f.script != null or f.instructions != null or f.cancelling != batch.cancelling or
                            (f.cancelling and f.stage != .running) or (f.stage == .reading) != (f.discovery != null) or
                            (f.stage == .reading or f.stage == .after) != (f.result != null)) return error.Corrupt;
                        switch (f.stage) {
                            .running => {},
                            .before => if (bound and !thread.settings.hooks.before_tool_call) return error.Corrupt,
                            .after => if (bound and !thread.settings.hooks.after_tool_call) return error.Corrupt,
                            .reading => if (kind != .read or f.result.?.status != .completed) return error.Corrupt,
                            .checking, .script, .binding_before, .binding => return error.Corrupt,
                        }
                        if (f.discovery) |d| if (d.id == ex.ticket.id or d.attempt == 0 or @backingInt(d.id) >= state.next_id or
                            (try index.seen.getOrPut(gpa, @fromBackingInt(@backingInt(d.id)))).found_existing) return error.Corrupt;
                        if (f.result) |r| if (r.call_id != call.id or !std.mem.eql(u8, r.name, call.name)) return error.Corrupt;
                        if (f.arguments != .object or (f.stage != .before and !try @import("dispatch.zig").valid(owner.allocator(), f))) return error.Corrupt;
                        if ((bound and !thread.settings.hooks.before_tool_call) or f.stage == .before) {
                            const expected = try std.json.Stringify.valueAlloc(owner.allocator(), call.arguments, .{});
                            const actual = try std.json.Stringify.valueAlloc(owner.allocator(), f.arguments, .{});
                            if (!std.mem.eql(u8, expected, actual)) return error.Corrupt;
                        }
                    },
                }
            }
            const limit = @import("../tools.zig").Reads.limit;
            if (live == 0 or live > limit or (batch.slots.len < declared and live != limit)) return error.Corrupt;
        } else if (ex.tool) |tool| {
            if (tool.waitingBinding()) return error.Corrupt;
            if (paired >= declared or tool.ticket.attempt == 0 or tool.ticket.id != calls[paired].id or
                !std.mem.eql(u8, tool.name, calls[paired].name) or (tool.stage == .after or tool.stage == .reading) != (tool.result != null) or tool.cancelling != ex.cancelling) return error.Corrupt;
            if ((tool.stage == .checking or tool.stage == .reading) != (tool.discovery != null)) return error.Corrupt;
            if (tool.discovery != null) {
                _ = try @import("../tools.zig").decode(owner.allocator(), tool.name, tool.arguments);
                if (tool.stage == .reading and !std.mem.eql(u8, tool.name, "read")) return error.Corrupt;
                if (tool.stage == .checking and !std.mem.eql(u8, tool.name, "write") and !std.mem.eql(u8, tool.name, "edit")) return error.Corrupt;
            }
            if (tool.result) |r| if (r.call_id != tool.ticket.id or !std.mem.eql(u8, r.name, tool.name)) return error.Corrupt;
            if ((tool.stage == .script) != (tool.script != null)) return error.Corrupt;
            if (tool.script) |script| {
                if (!std.mem.eql(u8, tool.name, "execute") or !try @import("dispatch.zig").valid(owner.allocator(), tool) or script.slots.len > 8 or script.deliveries.len + script.slots.len > 128 or (!script.ready and script.slots.len == 0)) return error.Corrupt;
                var used: [128]bool = @splat(false);
                for (script.slots) |slot| {
                    const f = slot.frame;
                    if (slot.call.index >= 128 or used[slot.call.index] or !std.mem.eql(u8, slot.call.name, f.name) or f.script != null or f.stage == .script or f.ticket.attempt == 0 or @backingInt(f.ticket.id) >= state.next_id or (try index.seen.getOrPut(gpa, @fromBackingInt(@backingInt(f.ticket.id)))).found_existing) return error.Corrupt;
                    used[slot.call.index] = true;
                    if ((f.stage == .after or f.stage == .reading) != (f.result != null) or (f.stage == .checking or f.stage == .reading) != (f.discovery != null)) return error.Corrupt;
                    if (bound and f.stage == .binding_before and !thread.settings.hooks.before_tool_call) return error.Corrupt;
                    if (f.waitingBinding() and (f.ticket.attempt != 1 or f.cancelling or f.arguments != .object or std.mem.findScalar(u8, f.name, '.') == null)) return error.Corrupt;
                    if (bound) {
                        if (!f.waitingBinding() and try @import("../codemode/catalog.zig").compatible(gpa, thread.caps.catalog, script.directory.?, f.name)) {
                            const d = thread.caps.catalog.lookup(f.name, true) orelse return error.BindingMismatch;
                            if (d.replay != f.replay or slot.serial != (d.execution_mode == .sequential) or slot.structured != (d.output_schema != null or thread.caps.catalog.find(d.name) != null)) return error.Corrupt;
                        }
                        if (f.stage != .before and !try @import("dispatch.zig").valid(owner.allocator(), f)) return error.Corrupt;
                        if (f.discovery != null and !std.mem.eql(u8, f.name, "read") and !std.mem.eql(u8, f.name, "edit") and !std.mem.eql(u8, f.name, "write")) return error.Corrupt;
                    }
                }
                for (script.deliveries) |d| {
                    if (d.call.index >= 128 or used[d.call.index] or @backingInt(d.ticket.id) >= state.next_id or (try index.seen.getOrPut(gpa, @fromBackingInt(@backingInt(d.ticket.id)))).found_existing) return error.Corrupt;
                    used[d.call.index] = true;
                }
            }
            if (!bound and tool.stage != .running and tool.stage != .script) return error.BindingMismatch;
            if (bound) {
                const kind = thread.caps.catalog.lookup(tool.name, false) orelse return error.BindingMismatch;
                if (kind.replay != tool.replay or (tool.stage == .before and !thread.settings.hooks.before_tool_call) or
                    (tool.stage == .after and !thread.settings.hooks.after_tool_call)) return error.BindingMismatch;
            }
        } else if (paired != declared or !bound) return error.BindingMismatch;
        if (!ex.cancelling and ex.options.max_output_tokens != null and thread.settings.limits.max_output_tokens != null and
            ex.options.max_output_tokens.? > thread.settings.limits.max_output_tokens.?) return error.InvalidLimits;
        if (!ex.cancelling and (!std.mem.eql(u8, thread.settings.model.provider, ex.model.provider) or
            !std.mem.eql(u8, thread.settings.model.id, ex.model.id))) return error.BindingMismatch;
        try index.seen.put(gpa, @fromBackingInt(@backingInt(ex.ticket.id)), {});
        try restoreSteering(thread, &index, ex.steering, ex.turn);
        try thread.store.owners.append(gpa, owner);
        owner = std.heap.ArenaAllocator.init(gpa);
        return ex;
    }
    if (open != null or paired != declared) return error.Corrupt;
    return null;
}

fn restoreSteering(thread: anytype, index: *Index, items: []const storage.Entry, turn: ids.EntryId) !void {
    for (items) |item| {
        if (item.turn != turn or item.data != .message or item.data.message != .user) return error.Corrupt;
        try index.check(thread.gpa, item);
        thread.store.steering_bytes += try wire.encodedSize(item.data.message);
        if (thread.store.steering_bytes > 4 * 1024 * 1024) return error.Corrupt;
        try thread.store.steering.append(thread.gpa, item);
    }
}
