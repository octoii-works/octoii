//! RFC-0004 §3: Pure deterministic `ScheduleEngine` for time (`interval`) and
//! `events.watch` (`event`) triggers with zero ambient clocks or OS I/O.
//!
//! Enforces overlap policy (`skip` | `queue`), chain-depth & cooldown cycle
//! guards, host-pressure backoff (no cursor advance under `elevated`/`critical`),
//! BLAKE3 output-summary noise reduction (`on_change`), consecutive-failure
//! circuit breaking (single critical alert on first trip), and `QuietHours` deferral.

const std = @import("std");
const core = @import("../core/root.zig");

pub const MAX_RUN_HISTORY_PER_TRIGGER: usize = 64;

pub const ScheduleError = error{
    Eperm,
    Enoent,
    Eexist,
    InvalidTrigger,
    OutOfMemory,
};

pub const OverlapPolicy = enum(u8) {
    skip = 0,
    queue = 1,
};

pub const NotifyPolicy = enum(u8) {
    on_change = 0,
    on_error = 1,
    always = 2,
};

pub const TriggerKind = union(enum) {
    interval: struct {
        interval_ms: u64,
    },
    event: struct {
        event_kind: []const u8,
        cooldown_ms: u64 = 0,
        max_chain_depth: u8 = 4,
    },
};

pub const QuietHours = struct {
    start_hour: u8,
    end_hour: u8,

    pub fn isValid(self: QuietHours) bool {
        return self.start_hour < 24 and self.end_hour < 24;
    }

    /// Half-open `[start_hour, end_hour)` supporting wraparound (e.g. `22..7`).
    /// `start_hour == end_hour` is disabled (`false`).
    pub fn containsHour(self: QuietHours, hour: u8) bool {
        if (!self.isValid() or hour >= 24) return false;
        if (self.start_hour == self.end_hour) return false;
        if (self.start_hour < self.end_hour) {
            return hour >= self.start_hour and hour < self.end_hour;
        }
        return hour >= self.start_hour or hour < self.end_hour;
    }
};

pub const TriggerAction = union(enum) {
    spawn: struct {
        session_id: core.SessionId,
        program: []const u8,
        args: []const []const u8 = &.{},
    },
    send: struct {
        session_id: core.SessionId,
        target: ?core.ProcInstance = null,
        prompt: []const u8,
    },
};

pub const TriggerSpec = struct {
    id: []const u8,
    kind: TriggerKind,
    action: TriggerAction,
    overlap: OverlapPolicy = .skip,
    notify: NotifyPolicy = .on_change,
    max_consecutive_failures: u32 = 5,
    timeout_ms: u64 = 300_000,
    quiet_hours: ?QuietHours = null,
    paused: bool = false,
    initial_next_due_ms: ?u64 = null,
};

pub const TriggerRunRecord = struct {
    run_id: u64,
    idempotency_key: []u8,
    scheduled_at_ms: u64,
    completed_at_ms: ?u64 = null,
    success: ?bool = null,
    output_hash: ?[32]u8 = null,

    fn deinit(self: *TriggerRunRecord, gpa: std.mem.Allocator) void {
        gpa.free(self.idempotency_key);
        self.* = undefined;
    }
};

pub const SkipReason = enum(u8) {
    active_run_skipped = 0,
    host_pressure_backoff = 1,
    cooldown_active = 2,
    chain_depth_exceeded = 3,
};

pub const TriggerDecision = union(enum) {
    dispatch: struct {
        trigger_id: []u8,
        run_id: u64,
        idempotency_key: []u8,
        action: TriggerAction,
        scheduled_at_ms: u64,
    },
    skipped: struct {
        trigger_id: []u8,
        reason: SkipReason,
    },
    paused_circuit_open: struct {
        trigger_id: []u8,
    },

    pub fn deinit(self: *TriggerDecision, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .dispatch => |*d| {
                gpa.free(d.trigger_id);
                gpa.free(d.idempotency_key);
                freeOwnedAction(gpa, d.action);
            },
            .skipped => |*s| gpa.free(s.trigger_id),
            .paused_circuit_open => |*p| gpa.free(p.trigger_id),
        }
        self.* = undefined;
    }
};

pub fn freeDecisions(gpa: std.mem.Allocator, decisions: []TriggerDecision) void {
    for (decisions) |*d| d.deinit(gpa);
    gpa.free(decisions);
}

pub const NotificationAction = union(enum) {
    none,
    send: struct {
        trigger_id: []const u8,
        run_id: u64,
        critical: bool,
        summary: []const u8,
    },
    deferred_quiet_hours: struct {
        trigger_id: []const u8,
        run_id: u64,
        summary: []const u8,
    },
};

pub const OutcomeReport = struct {
    notification: NotificationAction,
    tripped: bool,
    consecutive_failures: u32,
    circuit_open: bool,
};

pub const DeferredNotification = struct {
    trigger_id: []u8,
    run_id: u64,
    summary: []u8,
    recorded_ms: u64,

    pub fn deinit(self: *DeferredNotification, gpa: std.mem.Allocator) void {
        gpa.free(self.trigger_id);
        gpa.free(self.summary);
        self.* = undefined;
    }
};

pub fn freeDeferredNotifications(gpa: std.mem.Allocator, items: []DeferredNotification) void {
    for (items) |*item| item.deinit(gpa);
    gpa.free(items);
}

const OwnedKind = union(enum) {
    interval: struct {
        interval_ms: u64,
    },
    event: struct {
        event_kind: []u8,
        cooldown_ms: u64,
        max_chain_depth: u8,
    },

    fn deinit(self: *OwnedKind, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .interval => {},
            .event => |e| gpa.free(e.event_kind),
        }
    }
};

const OwnedAction = union(enum) {
    spawn: struct {
        session_id: core.SessionId,
        program: []u8,
        args: [][]u8,
    },
    send: struct {
        session_id: core.SessionId,
        target: ?core.ProcInstance,
        prompt: []u8,
    },

    fn cloneToTriggerAction(self: OwnedAction, gpa: std.mem.Allocator) std.mem.Allocator.Error!TriggerAction {
        return switch (self) {
            .spawn => |sp| blk: {
                const prog = try gpa.dupe(u8, sp.program);
                errdefer gpa.free(prog);
                const args_copy = try gpa.alloc([]const u8, sp.args.len);
                var n: usize = 0;
                errdefer {
                    for (args_copy[0..n]) |a| gpa.free(a);
                    gpa.free(args_copy);
                }
                for (sp.args, 0..) |a, i| {
                    args_copy[i] = try gpa.dupe(u8, a);
                    n += 1;
                }
                break :blk .{ .spawn = .{
                    .session_id = sp.session_id,
                    .program = prog,
                    .args = args_copy,
                } };
            },
            .send => |sn| .{ .send = .{
                .session_id = sn.session_id,
                .target = sn.target,
                .prompt = try gpa.dupe(u8, sn.prompt),
            } },
        };
    }

    fn deinit(self: *OwnedAction, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .spawn => |sp| {
                gpa.free(sp.program);
                for (sp.args) |a| gpa.free(a);
                gpa.free(sp.args);
            },
            .send => |sn| gpa.free(sn.prompt),
        }
    }
};

fn freeOwnedAction(gpa: std.mem.Allocator, action: TriggerAction) void {
    switch (action) {
        .spawn => |sp| {
            gpa.free(sp.program);
            for (sp.args) |a| gpa.free(a);
            gpa.free(sp.args);
        },
        .send => |sn| gpa.free(sn.prompt),
    }
}

pub const TriggerState = struct {
    id: []u8,
    kind: OwnedKind,
    action: OwnedAction,
    overlap: OverlapPolicy,
    notify: NotifyPolicy,
    max_consecutive_failures: u32,
    timeout_ms: u64,
    quiet_hours: ?QuietHours,

    paused: bool,
    circuit_open: bool = false,
    consecutive_failures: u32 = 0,
    in_flight_runs: u32 = 0,
    next_run_id: u64 = 1,

    next_due_ms: u64 = 0,
    paused_notice_sent: bool = false,
    last_triggered_ms: ?u64 = null,
    last_output_hash: ?[32]u8 = null,
    last_success: ?bool = null,

    history: std.ArrayList(TriggerRunRecord) = .empty,

    fn deinit(self: *TriggerState, gpa: std.mem.Allocator) void {
        gpa.free(self.id);
        self.kind.deinit(gpa);
        self.action.deinit(gpa);
        for (self.history.items) |*rec| rec.deinit(gpa);
        self.history.deinit(gpa);
        self.* = undefined;
    }

    fn recordRunStart(
        self: *TriggerState,
        gpa: std.mem.Allocator,
        run_id: u64,
        idempotency_key: []const u8,
        scheduled_at_ms: u64,
    ) std.mem.Allocator.Error!void {
        if (self.history.items.len >= MAX_RUN_HISTORY_PER_TRIGGER) {
            var evicted = self.history.orderedRemove(0);
            evicted.deinit(gpa);
        }
        try self.history.append(gpa, .{
            .run_id = run_id,
            .idempotency_key = try gpa.dupe(u8, idempotency_key),
            .scheduled_at_ms = scheduled_at_ms,
        });
    }
};

pub const ScheduleEngine = struct {
    gpa: std.mem.Allocator,
    triggers: std.array_hash_map.String(*TriggerState) = .empty,
    deferred_notifications: std.ArrayList(DeferredNotification) = .empty,

    pub fn init(gpa: std.mem.Allocator) ScheduleEngine {
        return .{ .gpa = gpa };
    }

    pub fn deinit(self: *ScheduleEngine) void {
        var it = self.triggers.iterator();
        while (it.next()) |kv| {
            kv.value_ptr.*.deinit(self.gpa);
            self.gpa.destroy(kv.value_ptr.*);
        }
        self.triggers.deinit(self.gpa);
        for (self.deferred_notifications.items) |*dn| dn.deinit(self.gpa);
        self.deferred_notifications.deinit(self.gpa);
        self.* = undefined;
    }

    pub fn register(self: *ScheduleEngine, spec: TriggerSpec, now_ms: u64) ScheduleError!void {
        if (spec.id.len == 0 or spec.timeout_ms == 0) return error.InvalidTrigger;
        if (spec.max_consecutive_failures == 0) return error.InvalidTrigger;
        if (spec.quiet_hours) |qh| {
            if (!qh.isValid()) return error.InvalidTrigger;
        }
        if (self.triggers.contains(spec.id)) return error.Eexist;

        switch (spec.kind) {
            .interval => |iv| if (iv.interval_ms == 0) return error.InvalidTrigger,
            .event => |ev| if (ev.event_kind.len == 0) return error.InvalidTrigger,
        }
        switch (spec.action) {
            .spawn => |sp| if (sp.program.len == 0) return error.InvalidTrigger,
            .send => {},
        }

        const state = try self.gpa.create(TriggerState);
        errdefer self.gpa.destroy(state);

        const id_dup = try self.gpa.dupe(u8, spec.id);
        errdefer self.gpa.free(id_dup);

        var owned_kind: OwnedKind = switch (spec.kind) {
            .interval => |iv| .{ .interval = .{ .interval_ms = iv.interval_ms } },
            .event => |ev| .{ .event = .{
                .event_kind = try self.gpa.dupe(u8, ev.event_kind),
                .cooldown_ms = ev.cooldown_ms,
                .max_chain_depth = ev.max_chain_depth,
            } },
        };
        errdefer owned_kind.deinit(self.gpa);

        var owned_action: OwnedAction = switch (spec.action) {
            .spawn => |sp| blk: {
                const prog = try self.gpa.dupe(u8, sp.program);
                errdefer self.gpa.free(prog);
                const args_dup = try self.gpa.alloc([]u8, sp.args.len);
                var n: usize = 0;
                errdefer {
                    for (args_dup[0..n]) |a| self.gpa.free(a);
                    self.gpa.free(args_dup);
                }
                for (sp.args, 0..) |a, i| {
                    args_dup[i] = try self.gpa.dupe(u8, a);
                    n += 1;
                }
                break :blk .{ .spawn = .{
                    .session_id = sp.session_id,
                    .program = prog,
                    .args = args_dup,
                } };
            },
            .send => |sn| .{ .send = .{
                .session_id = sn.session_id,
                .target = sn.target,
                .prompt = try self.gpa.dupe(u8, sn.prompt),
            } },
        };
        errdefer owned_action.deinit(self.gpa);

        const next_due: u64 = switch (spec.kind) {
            .interval => |iv| spec.initial_next_due_ms orelse (now_ms +| iv.interval_ms),
            .event => 0,
        };

        state.* = .{
            .id = id_dup,
            .kind = owned_kind,
            .action = owned_action,
            .overlap = spec.overlap,
            .notify = spec.notify,
            .max_consecutive_failures = spec.max_consecutive_failures,
            .timeout_ms = spec.timeout_ms,
            .quiet_hours = spec.quiet_hours,
            .paused = spec.paused,
            .next_due_ms = next_due,
        };

        try self.triggers.put(self.gpa, state.id, state);
    }

    pub fn pause(self: *ScheduleEngine, id: []const u8) ScheduleError!void {
        const st = self.triggers.get(id) orelse return error.Enoent;
        st.paused = true;
        st.paused_notice_sent = false;
    }

    pub fn resumeTrigger(self: *ScheduleEngine, id: []const u8, now_ms: u64) ScheduleError!void {
        const st = self.triggers.get(id) orelse return error.Enoent;
        st.paused = false;
        st.circuit_open = false;
        st.consecutive_failures = 0;
        st.paused_notice_sent = false;
        switch (st.kind) {
            .interval => |iv| st.next_due_ms = now_ms +| iv.interval_ms,
            .event => {},
        }
    }

    pub fn getState(self: *const ScheduleEngine, id: []const u8) ?*const TriggerState {
        return self.triggers.get(id);
    }

    pub fn pollIntervalDue(
        self: *ScheduleEngine,
        now_ms: u64,
        host_pressure: core.PressureLevel,
    ) ScheduleError![]TriggerDecision {
        var out: std.ArrayList(TriggerDecision) = .empty;
        errdefer {
            for (out.items) |*d| d.deinit(self.gpa);
            out.deinit(self.gpa);
        }

        var it = self.triggers.iterator();
        while (it.next()) |kv| {
            const st = kv.value_ptr.*;
            const iv = switch (st.kind) {
                .interval => |v| v,
                .event => continue,
            };

            if (now_ms < st.next_due_ms) continue;

            if (st.paused or st.circuit_open) {
                if (!st.paused_notice_sent) {
                    st.paused_notice_sent = true;
                    try out.append(self.gpa, .{ .paused_circuit_open = .{
                        .trigger_id = try self.gpa.dupe(u8, st.id),
                    } });
                }
                continue;
            }

            if (host_pressure == .elevated or host_pressure == .critical) {
                // Back off WITHOUT advancing `next_due_ms` cursor so work resumes once pressure clears.
                try out.append(self.gpa, .{ .skipped = .{
                    .trigger_id = try self.gpa.dupe(u8, st.id),
                    .reason = .host_pressure_backoff,
                } });
                continue;
            }

            if (st.in_flight_runs > 0 and st.overlap == .skip) {
                st.next_due_ms = advanceIntervalCursor(st.next_due_ms, iv.interval_ms, now_ms);
                try out.append(self.gpa, .{ .skipped = .{
                    .trigger_id = try self.gpa.dupe(u8, st.id),
                    .reason = .active_run_skipped,
                } });
                continue;
            }

            const run_id = st.next_run_id;
            const idem = try std.fmt.allocPrint(self.gpa, "{s}:{d}", .{ st.id, run_id });
            errdefer self.gpa.free(idem);

            const trig_dup = try self.gpa.dupe(u8, st.id);
            errdefer self.gpa.free(trig_dup);

            const act_copy = try st.action.cloneToTriggerAction(self.gpa);
            errdefer freeOwnedAction(self.gpa, act_copy);

            try st.recordRunStart(self.gpa, run_id, idem, now_ms);

            st.next_run_id += 1;
            st.in_flight_runs += 1;
            st.next_due_ms = advanceIntervalCursor(st.next_due_ms, iv.interval_ms, now_ms);

            try out.append(self.gpa, .{ .dispatch = .{
                .trigger_id = trig_dup,
                .run_id = run_id,
                .idempotency_key = idem,
                .action = act_copy,
                .scheduled_at_ms = now_ms,
            } });
        }

        return try out.toOwnedSlice(self.gpa);
    }

    pub fn handleEvent(
        self: *ScheduleEngine,
        event_kind: []const u8,
        chain_depth: u8,
        now_ms: u64,
        host_pressure: core.PressureLevel,
    ) ScheduleError![]TriggerDecision {
        var out: std.ArrayList(TriggerDecision) = .empty;
        errdefer {
            for (out.items) |*d| d.deinit(self.gpa);
            out.deinit(self.gpa);
        }

        var it = self.triggers.iterator();
        while (it.next()) |kv| {
            const st = kv.value_ptr.*;
            const ev = switch (st.kind) {
                .event => |v| v,
                .interval => continue,
            };
            if (!std.mem.eql(u8, ev.event_kind, event_kind)) continue;

            if (chain_depth >= ev.max_chain_depth) {
                try out.append(self.gpa, .{ .skipped = .{
                    .trigger_id = try self.gpa.dupe(u8, st.id),
                    .reason = .chain_depth_exceeded,
                } });
                continue;
            }

            if (st.paused or st.circuit_open) {
                if (!st.paused_notice_sent) {
                    st.paused_notice_sent = true;
                    try out.append(self.gpa, .{ .paused_circuit_open = .{
                        .trigger_id = try self.gpa.dupe(u8, st.id),
                    } });
                }
                continue;
            }

            if (host_pressure == .elevated or host_pressure == .critical) {
                try out.append(self.gpa, .{ .skipped = .{
                    .trigger_id = try self.gpa.dupe(u8, st.id),
                    .reason = .host_pressure_backoff,
                } });
                continue;
            }

            if (st.last_triggered_ms) |last| {
                if (now_ms < last +| ev.cooldown_ms) {
                    try out.append(self.gpa, .{ .skipped = .{
                        .trigger_id = try self.gpa.dupe(u8, st.id),
                        .reason = .cooldown_active,
                    } });
                    continue;
                }
            }

            if (st.in_flight_runs > 0 and st.overlap == .skip) {
                try out.append(self.gpa, .{ .skipped = .{
                    .trigger_id = try self.gpa.dupe(u8, st.id),
                    .reason = .active_run_skipped,
                } });
                continue;
            }

            const run_id = st.next_run_id;
            const idem = try std.fmt.allocPrint(self.gpa, "{s}:{d}", .{ st.id, run_id });
            errdefer self.gpa.free(idem);

            const trig_dup = try self.gpa.dupe(u8, st.id);
            errdefer self.gpa.free(trig_dup);

            const act_copy = try st.action.cloneToTriggerAction(self.gpa);
            errdefer freeOwnedAction(self.gpa, act_copy);

            try st.recordRunStart(self.gpa, run_id, idem, now_ms);

            st.next_run_id += 1;
            st.in_flight_runs += 1;
            st.last_triggered_ms = now_ms;

            try out.append(self.gpa, .{ .dispatch = .{
                .trigger_id = trig_dup,
                .run_id = run_id,
                .idempotency_key = idem,
                .action = act_copy,
                .scheduled_at_ms = now_ms,
            } });
        }

        return try out.toOwnedSlice(self.gpa);
    }

    pub fn recordOutcome(
        self: *ScheduleEngine,
        id: []const u8,
        run_id: u64,
        success: bool,
        output_summary: []const u8,
        now_ms: u64,
        local_hour: u8,
    ) ScheduleError!OutcomeReport {
        const st = self.triggers.get(id) orelse return error.Enoent;

        var rec_ptr: ?*TriggerRunRecord = null;
        for (st.history.items) |*rec| {
            if (rec.run_id == run_id) {
                rec_ptr = rec;
                break;
            }
        }
        const rec = rec_ptr orelse return error.Enoent;
        if (rec.completed_at_ms != null) return error.Eexist;

        var digest: [32]u8 = undefined;
        std.crypto.hash.Blake3.hash(output_summary, &digest, .{});

        rec.completed_at_ms = now_ms;
        rec.success = success;
        rec.output_hash = digest;
        st.in_flight_runs -|= 1;

        const changed = st.last_output_hash == null or
            !std.mem.eql(u8, &st.last_output_hash.?, &digest) or
            st.last_success != success;

        st.last_output_hash = digest;
        st.last_success = success;

        var tripped = false;
        if (success) {
            st.consecutive_failures = 0;
        } else {
            st.consecutive_failures +|= 1;
            if (!st.circuit_open and st.consecutive_failures >= st.max_consecutive_failures) {
                st.circuit_open = true;
                st.paused_notice_sent = false;
                tripped = true;
            }
        }

        if (tripped) {
            return .{
                .notification = .{ .send = .{
                    .trigger_id = st.id,
                    .run_id = run_id,
                    .critical = true,
                    .summary = output_summary,
                } },
                .tripped = true,
                .consecutive_failures = st.consecutive_failures,
                .circuit_open = st.circuit_open,
            };
        }

        const should_notify = switch (st.notify) {
            .on_change => changed,
            .on_error => !success,
            .always => true,
        };

        var notif: NotificationAction = .none;
        if (should_notify) {
            const in_quiet = if (st.quiet_hours) |qh| qh.containsHour(local_hour) else false;
            if (in_quiet) {
                const tid_dup = try self.gpa.dupe(u8, st.id);
                errdefer self.gpa.free(tid_dup);
                const sum_dup = try self.gpa.dupe(u8, output_summary);
                errdefer self.gpa.free(sum_dup);
                try self.deferred_notifications.append(self.gpa, .{
                    .trigger_id = tid_dup,
                    .run_id = run_id,
                    .summary = sum_dup,
                    .recorded_ms = now_ms,
                });
                notif = .{ .deferred_quiet_hours = .{
                    .trigger_id = st.id,
                    .run_id = run_id,
                    .summary = output_summary,
                } };
            } else {
                notif = .{ .send = .{
                    .trigger_id = st.id,
                    .run_id = run_id,
                    .critical = false,
                    .summary = output_summary,
                } };
            }
        }

        return .{
            .notification = notif,
            .tripped = false,
            .consecutive_failures = st.consecutive_failures,
            .circuit_open = st.circuit_open,
        };
    }

    pub fn drainDeferredNotifications(self: *ScheduleEngine) std.mem.Allocator.Error![]DeferredNotification {
        return try self.deferred_notifications.toOwnedSlice(self.gpa);
    }
};

fn advanceIntervalCursor(due_ms: u64, interval_ms: u64, now_ms: u64) u64 {
    if (now_ms < due_ms) return due_ms;
    const elapsed = now_ms - due_ms;
    const steps = (elapsed / interval_ms) + 1;
    return due_ms +| (steps *| interval_ms);
}

test "ScheduleEngine interval backoff, overlap, pause once, circuit trip once, on_change BLAKE3, and QuietHours" {
    const gpa = std.testing.allocator;
    const sid = core.SessionId.fromBytes(@splat(0x21));

    // QuietHours wraparound & non-wraparound check
    const night: QuietHours = .{ .start_hour = 22, .end_hour = 7 };
    try std.testing.expect(night.containsHour(22));
    try std.testing.expect(night.containsHour(23));
    try std.testing.expect(night.containsHour(0));
    try std.testing.expect(night.containsHour(6));
    try std.testing.expect(!night.containsHour(7));
    try std.testing.expect(!night.containsHour(15));

    const daytime: QuietHours = .{ .start_hour = 12, .end_hour = 14 };
    try std.testing.expect(daytime.containsHour(12));
    try std.testing.expect(daytime.containsHour(13));
    try std.testing.expect(!daytime.containsHour(14));

    var eng = ScheduleEngine.init(gpa);
    defer eng.deinit();

    try eng.register(.{
        .id = "nightly",
        .kind = .{ .interval = .{ .interval_ms = 1000 } },
        .action = .{ .send = .{ .session_id = sid, .prompt = "check" } },
        .overlap = .skip,
        .notify = .on_change,
        .max_consecutive_failures = 3,
        .quiet_hours = night,
        .initial_next_due_ms = 1000,
    }, 0);

    // 1. Before due -> empty
    const d0 = try eng.pollIntervalDue(999, .normal);
    defer freeDecisions(gpa, d0);
    try std.testing.expectEqual(@as(usize, 0), d0.len);

    // 2. Host pressure elevated -> backs off WITHOUT advancing next_due_ms
    const d1 = try eng.pollIntervalDue(1000, .elevated);
    defer freeDecisions(gpa, d1);
    try std.testing.expectEqual(@as(usize, 1), d1.len);
    try std.testing.expectEqual(SkipReason.host_pressure_backoff, d1[0].skipped.reason);
    try std.testing.expectEqual(@as(u64, 1000), eng.getState("nightly").?.next_due_ms);

    // 3. Pressure normal -> dispatches run 1 and advances next_due_ms to 2000
    const d2 = try eng.pollIntervalDue(1100, .normal);
    defer freeDecisions(gpa, d2);
    try std.testing.expectEqual(@as(usize, 1), d2.len);
    try std.testing.expectEqual(@as(u64, 1), d2[0].dispatch.run_id);
    try std.testing.expectEqualStrings("nightly:1", d2[0].dispatch.idempotency_key);
    try std.testing.expectEqual(@as(u64, 2000), eng.getState("nightly").?.next_due_ms);

    // 4. Overlap skip while run 1 is still in flight at t=2000
    const d3 = try eng.pollIntervalDue(2000, .normal);
    defer freeDecisions(gpa, d3);
    try std.testing.expectEqual(@as(usize, 1), d3.len);
    try std.testing.expectEqual(SkipReason.active_run_skipped, d3[0].skipped.reason);
    try std.testing.expectEqual(@as(u64, 3000), eng.getState("nightly").?.next_due_ms);

    // 5. Outcome during QuietHours defers non-critical send; identical output suppresses notify (`on_change`)
    const out1 = try eng.recordOutcome("nightly", 1, true, "all green", 2100, 23);
    try std.testing.expect(!out1.tripped);
    try std.testing.expect(out1.notification == .deferred_quiet_hours);

    const d4 = try eng.pollIntervalDue(3000, .normal);
    defer freeDecisions(gpa, d4);
    try std.testing.expectEqual(@as(u64, 2), d4[0].dispatch.run_id);
    const out2 = try eng.recordOutcome("nightly", 2, true, "all green", 3100, 12);
    try std.testing.expect(out2.notification == .none);

    // 6. 3 consecutive failures trip circuit breaker ONCE with critical=true even inside QuietHours
    var r_id: u64 = 3;
    while (r_id <= 5) : (r_id += 1) {
        const d_fail = try eng.pollIntervalDue(r_id * 1000 + 1000, .normal);
        defer freeDecisions(gpa, d_fail);
        const fail_rep = try eng.recordOutcome("nightly", d_fail[0].dispatch.run_id, false, "boom", r_id * 1000 + 1100, 23);
        if (r_id < 5) {
            try std.testing.expect(!fail_rep.tripped);
            try std.testing.expect(!fail_rep.circuit_open);
        } else {
            try std.testing.expect(fail_rep.tripped);
            try std.testing.expect(fail_rep.circuit_open);
            try std.testing.expect(fail_rep.notification == .send);
            try std.testing.expect(fail_rep.notification.send.critical);
        }
    }

    // 7. When circuit_open and due, returns paused_circuit_open ONCE and stays silent on next poll
    const d_open1 = try eng.pollIntervalDue(7000, .normal);
    defer freeDecisions(gpa, d_open1);
    try std.testing.expectEqual(@as(usize, 1), d_open1.len);
    try std.testing.expect(d_open1[0] == .paused_circuit_open);

    const d_open2 = try eng.pollIntervalDue(8000, .normal);
    defer freeDecisions(gpa, d_open2);
    try std.testing.expectEqual(@as(usize, 0), d_open2.len);

    // Draining deferred notifications frees cleanly
    const deferred = try eng.drainDeferredNotifications();
    defer freeDeferredNotifications(gpa, deferred);
    try std.testing.expectEqual(@as(usize, 2), deferred.len);

    // Resume resets circuit breaker cleanly
    try eng.resumeTrigger("nightly", 8500);
    try std.testing.expect(!eng.getState("nightly").?.circuit_open);
}

test "ScheduleEngine event triggers enforce chain_depth, cooldown, and overlap.queue" {
    const gpa = std.testing.allocator;
    const sid = core.SessionId.fromBytes(@splat(0x33));

    var eng = ScheduleEngine.init(gpa);
    defer eng.deinit();

    try eng.register(.{
        .id = "on_sync",
        .kind = .{ .event = .{
            .event_kind = "node.synced",
            .cooldown_ms = 500,
            .max_chain_depth = 3,
        } },
        .action = .{ .spawn = .{
            .session_id = sid,
            .program = "/bin/echo",
            .args = &.{"synced"},
        } },
        .overlap = .queue,
        .notify = .always,
    }, 0);

    // Chain depth reached -> rejected
    const d_depth = try eng.handleEvent("node.synced", 3, 1000, .normal);
    defer freeDecisions(gpa, d_depth);
    try std.testing.expectEqual(SkipReason.chain_depth_exceeded, d_depth[0].skipped.reason);

    // Valid event dispatch at t=1000
    const d1 = try eng.handleEvent("node.synced", 1, 1000, .normal);
    defer freeDecisions(gpa, d1);
    try std.testing.expect(d1[0] == .dispatch);
    try std.testing.expectEqual(@as(u64, 1), d1[0].dispatch.run_id);

    // Within cooldown -> skipped
    const d_cd = try eng.handleEvent("node.synced", 1, 1200, .normal);
    defer freeDecisions(gpa, d_cd);
    try std.testing.expectEqual(SkipReason.cooldown_active, d_cd[0].skipped.reason);

    // After cooldown even while run 1 is still in flight -> queued (overlap = .queue)
    const d2 = try eng.handleEvent("node.synced", 1, 1500, .normal);
    defer freeDecisions(gpa, d2);
    try std.testing.expect(d2[0] == .dispatch);
    try std.testing.expectEqual(@as(u64, 2), d2[0].dispatch.run_id);
    try std.testing.expectEqualStrings("on_sync:2", d2[0].dispatch.idempotency_key);
    try std.testing.expectEqual(@as(u32, 2), eng.getState("on_sync").?.in_flight_runs);
}
