//! RFC-0002 §1.1, §1.3 & §3: Process I/O, lifecycle, `ExitReason`, `SizeOwnerQueue`,
//! O(depth) `WaitGraph` `EDEADLK` cycle detector, and 3-level `PressureLevel` guard.

const std = @import("std");
const ids = @import("ids.zig");
const kernel_error = @import("error.zig");
const terminal = @import("terminal.zig");

pub const StopSignal = enum(u8) {
    interrupt = 0,
    terminate = 1,
    kill = 2,

    pub const default: StopSignal = .terminate;

    pub fn asStr(self: StopSignal) []const u8 {
        return switch (self) {
            .interrupt => "interrupt",
            .terminate => "terminate",
            .kill => "kill",
        };
    }

    pub fn fromStr(s: []const u8) ?StopSignal {
        if (std.mem.eql(u8, s, "interrupt")) return .interrupt;
        if (std.mem.eql(u8, s, "terminate")) return .terminate;
        if (std.mem.eql(u8, s, "kill")) return .kill;
        return null;
    }
};

/// UTF-8 byte offset span `[start, end)` of a match inside `GrepMatch.text`.
pub const GrepSpan = struct {
    start: u32,
    end: u32,
};

/// Structured server-side scrollback search query (`proc.grep`).
pub const GrepQuery = struct {
    pub const default_max_matches: u16 = 100;

    pattern: []const u8,
    regex: bool = false,
    case_insensitive: bool = false,
    smart_case: bool = false,
    word: bool = false,
    invert_match: bool = false,
    context_before: u8 = 0,
    context_after: u8 = 0,
    max_matches: u16 = default_max_matches,

    pub fn literal(pattern: []const u8) GrepQuery {
        return .{ .pattern = pattern, .regex = false };
    }

    pub fn initRegex(pattern: []const u8) GrepQuery {
        return .{ .pattern = pattern, .regex = true };
    }
};

pub const GrepMatch = struct {
    line: u64,
    text: []const u8,
    is_match: bool = true,
    spans: []const GrepSpan = &.{},
};

pub const ProcReadSnapshot = struct {
    target: ids.ProcInstance,
    cols: u16,
    rows: u16,
    in_alt_screen: bool,
    visible_text: []const u8,
    history_tail: ?[]const u8 = null,
    last_resume_tool: ?[]const u8 = null,
    last_resume_id: ?[]const u8 = null,
    last_command_output: ?[]const u8 = null,
    last_command_exit_code: ?i32 = null,
    last_region_output: ?[]const u8 = null,
};

pub const ProcIo = enum(u8) {
    pty = 0,
    pipe = 1,

    pub const default: ProcIo = .pty;

    pub fn asStr(self: ProcIo) []const u8 {
        return switch (self) {
            .pty => "pty",
            .pipe => "pipe",
        };
    }

    pub fn fromStr(s: []const u8) ?ProcIo {
        if (std.mem.eql(u8, s, "pty")) return .pty;
        if (std.mem.eql(u8, s, "pipe")) return .pipe;
        return null;
    }
};

pub const ParentExitPolicy = enum(u8) {
    cascade_stop = 0,
    detached = 1,

    pub fn asStr(self: ParentExitPolicy) []const u8 {
        return switch (self) {
            .cascade_stop => "cascade_stop",
            .detached => "detached",
        };
    }

    pub fn fromStr(s: []const u8) ?ParentExitPolicy {
        if (std.mem.eql(u8, s, "cascade_stop")) return .cascade_stop;
        if (std.mem.eql(u8, s, "detached")) return .detached;
        return null;
    }
};

pub const ExitReason = union(enum) {
    code: i32,
    signal: i32,
    oom_killed,
    host_pressure_killed,
    budget_exceeded,
    stopped_by_caller,
    lost,

    pub fn eql(a: ExitReason, b: ExitReason) bool {
        if (@as(std.meta.Tag(ExitReason), a) != @as(std.meta.Tag(ExitReason), b)) return false;
        return switch (a) {
            .code => |c| c == b.code,
            .signal => |s| s == b.signal,
            else => true,
        };
    }
};

pub const BlockedKind = enum(u8) {
    permission = 0,
    question = 1,
    auth = 2,
    resource_paused = 3,

    pub fn asStr(self: BlockedKind) []const u8 {
        return switch (self) {
            .permission => "permission",
            .question => "question",
            .auth => "auth",
            .resource_paused => "resource_paused",
        };
    }

    pub fn fromStr(s: []const u8) ?BlockedKind {
        if (std.mem.eql(u8, s, "permission")) return .permission;
        if (std.mem.eql(u8, s, "question")) return .question;
        if (std.mem.eql(u8, s, "auth")) return .auth;
        if (std.mem.eql(u8, s, "resource_paused")) return .resource_paused;
        return null;
    }
};

pub const ProcActivity = union(enum) {
    idle,
    working: struct { progress: ?u8 },
    blocked: struct { kind: BlockedKind, summary: []const u8 },
    done,
    @"error": struct { summary: []const u8 },

    pub fn eql(a: ProcActivity, b: ProcActivity) bool {
        if (@as(std.meta.Tag(ProcActivity), a) != @as(std.meta.Tag(ProcActivity), b)) return false;
        return switch (a) {
            .idle, .done => true,
            .working => |w| w.progress == b.working.progress,
            .blocked => |blk| blk.kind == b.blocked.kind and std.mem.eql(u8, blk.summary, b.blocked.summary),
            .@"error" => |e| std.mem.eql(u8, e.summary, b.@"error".summary),
        };
    }
};

pub const SizeClaimMode = enum(u8) {
    /// Become owner if vacant; otherwise queue politely without disrupting the active owner.
    request = 0,
    /// Explicitly preempt the current owner (old owner yields; prevents SIGWINCH ping-pong).
    take = 1,

    pub fn asStr(self: SizeClaimMode) []const u8 {
        return switch (self) {
            .request => "request",
            .take => "take",
        };
    }

    pub fn fromStr(s: []const u8) ?SizeClaimMode {
        if (std.mem.eql(u8, s, "request")) return .request;
        if (std.mem.eql(u8, s, "take")) return .take;
        return null;
    }
};

pub const SizeOwnerSnapshot = struct {
    owner: ?ids.TerminalAttachmentId,
    size_epoch: u64,
    size: terminal.PtySize,
};

pub const SizeClaimResult = struct {
    snapshot: SizeOwnerSnapshot,
    resized: bool,
};

/// Per-Proc PTY `Size Owner` arbitration queue decoupled from writable input (`proc.attach`).
pub const SizeOwnerQueue = struct {
    pub const Waiter = struct {
        attachment: ids.TerminalAttachmentId,
        size: terminal.PtySize,
    };

    owner: ?ids.TerminalAttachmentId = null,
    size_epoch: u64 = 0,
    size: terminal.PtySize = .default,
    waiters: std.ArrayList(Waiter) = .empty,

    pub fn init(initial_size: terminal.PtySize) SizeOwnerQueue {
        return .{
            .owner = null,
            .size_epoch = 0,
            .size = initial_size,
            .waiters = .empty,
        };
    }

    pub fn deinit(self: *SizeOwnerQueue, gpa: std.mem.Allocator) void {
        self.waiters.deinit(gpa);
        self.* = undefined;
    }

    pub fn snapshot(self: *const SizeOwnerQueue) SizeOwnerSnapshot {
        return .{
            .owner = self.owner,
            .size_epoch = self.size_epoch,
            .size = self.size,
        };
    }

    /// Claims or requests size ownership. Read-only attachments (`writable == false`) are rejected with `error.Eperm`.
    pub fn claim(
        self: *SizeOwnerQueue,
        gpa: std.mem.Allocator,
        attachment: ids.TerminalAttachmentId,
        writable: bool,
        mode: SizeClaimMode,
        size: terminal.PtySize,
    ) (kernel_error.Error || std.mem.Allocator.Error)!SizeClaimResult {
        if (!writable) return error.Eperm;
        if (!size.isValid()) return error.Einternal;

        if (self.owner) |cur| {
            if (cur.eql(attachment)) {
                const resized = !self.size.eql(size);
                self.size = size;
                return .{ .snapshot = self.snapshot(), .resized = resized };
            }
        }

        if (self.owner == null) {
            self.removeWaiter(attachment);
            self.owner = attachment;
            self.size_epoch += 1;
            const resized = !self.size.eql(size);
            self.size = size;
            return .{ .snapshot = self.snapshot(), .resized = resized };
        }

        switch (mode) {
            .request => {
                for (self.waiters.items) |*w| {
                    if (w.attachment.eql(attachment)) {
                        w.size = size;
                        return .{ .snapshot = self.snapshot(), .resized = false };
                    }
                }
                try self.waiters.append(gpa, .{ .attachment = attachment, .size = size });
                return .{ .snapshot = self.snapshot(), .resized = false };
            },
            .take => {
                self.removeWaiter(attachment);
                self.owner = attachment;
                self.size_epoch += 1;
                const resized = !self.size.eql(size);
                self.size = size;
                return .{ .snapshot = self.snapshot(), .resized = resized };
            },
        }
    }

    /// Releases ownership or removes from wait queue, automatically promoting the head waiter.
    pub fn release(self: *SizeOwnerQueue, attachment: ids.TerminalAttachmentId) SizeClaimResult {
        self.removeWaiter(attachment);
        const cur = self.owner orelse return .{ .snapshot = self.snapshot(), .resized = false };
        if (!cur.eql(attachment)) {
            return .{ .snapshot = self.snapshot(), .resized = false };
        }

        if (self.waiters.items.len > 0) {
            const next = self.waiters.orderedRemove(0);
            self.owner = next.attachment;
            self.size_epoch += 1;
            const resized = !self.size.eql(next.size);
            self.size = next.size;
            return .{ .snapshot = self.snapshot(), .resized = resized };
        }

        self.owner = null;
        self.size_epoch += 1;
        return .{ .snapshot = self.snapshot(), .resized = false };
    }

    fn removeWaiter(self: *SizeOwnerQueue, attachment: ids.TerminalAttachmentId) void {
        var i: usize = 0;
        while (i < self.waiters.items.len) {
            if (self.waiters.items[i].attachment.eql(attachment)) {
                _ = self.waiters.orderedRemove(i);
            } else {
                i += 1;
            }
        }
    }
};

/// Directed wait-for graph for `proc.send --wait` enforcing O(depth) deadlock rejection (`error.Edeadlk`).
pub const WaitGraph = struct {
    edges: std.AutoHashMapUnmanaged(ids.ProcId, std.ArrayList(ids.ProcId)) = .empty,

    pub const empty: WaitGraph = .{};

    pub fn deinit(self: *WaitGraph, gpa: std.mem.Allocator) void {
        var it = self.edges.valueIterator();
        while (it.next()) |list| {
            list.deinit(gpa);
        }
        self.edges.deinit(gpa);
        self.* = .empty;
    }

    /// Registers that `waiter` is waiting on all `targets`.
    /// Rejects self-wait or any cycle (`A -> ... -> A`) atomically with `error.Edeadlk` without mutating state.
    pub fn registerWait(
        self: *WaitGraph,
        gpa: std.mem.Allocator,
        waiter: ids.ProcId,
        targets: []const ids.ProcId,
    ) (kernel_error.Error || std.mem.Allocator.Error)!void {
        if (targets.len == 0) return;

        var stack: std.ArrayList(ids.ProcId) = .empty;
        defer stack.deinit(gpa);

        var visited: std.AutoHashMapUnmanaged(ids.ProcId, void) = .empty;
        defer visited.deinit(gpa);

        for (targets) |t| {
            if (t.eql(waiter)) return error.Edeadlk;
            try stack.append(gpa, t);
        }

        while (stack.items.len > 0) {
            const node = stack.pop().?;
            const gop = try visited.getOrPut(gpa, node);
            if (gop.found_existing) continue;

            if (self.edges.get(node)) |next_targets| {
                for (next_targets.items) |next| {
                    if (next.eql(waiter)) return error.Edeadlk;
                    if (!visited.contains(next)) {
                        try stack.append(gpa, next);
                    }
                }
            }
        }

        const entry = try self.edges.getOrPut(gpa, waiter);
        if (!entry.found_existing) {
            entry.value_ptr.* = .empty;
        }
        errdefer {
            if (!entry.found_existing and entry.value_ptr.items.len == 0) {
                _ = self.edges.remove(waiter);
            }
        }

        for (targets) |t| {
            if (!containsProc(entry.value_ptr.items, t)) {
                try entry.value_ptr.append(gpa, t);
            }
        }
    }

    pub fn clearWaiter(self: *WaitGraph, gpa: std.mem.Allocator, waiter: ids.ProcId) void {
        if (self.edges.fetchRemove(waiter)) |kv| {
            var list = kv.value;
            list.deinit(gpa);
        }
    }

    pub fn removeProc(self: *WaitGraph, gpa: std.mem.Allocator, proc_id: ids.ProcId) void {
        self.clearWaiter(gpa, proc_id);

        var empty_waiters: std.ArrayList(ids.ProcId) = .empty;
        defer empty_waiters.deinit(gpa);

        var it = self.edges.iterator();
        while (it.next()) |entry| {
            const list = entry.value_ptr;
            var i: usize = 0;
            while (i < list.items.len) {
                if (list.items[i].eql(proc_id)) {
                    _ = list.swapRemove(i);
                } else {
                    i += 1;
                }
            }
            if (list.items.len == 0) {
                empty_waiters.append(gpa, entry.key_ptr.*) catch {};
            }
        }
        for (empty_waiters.items) |w| {
            self.clearWaiter(gpa, w);
        }
    }

    fn containsProc(items: []const ids.ProcId, target: ids.ProcId) bool {
        for (items) |item| {
            if (item.eql(target)) return true;
        }
        return false;
    }
};

/// RFC-0002 §1.1: Normalized 3-level host resource pressure state.
pub const PressureLevel = enum(u8) {
    normal = 0,
    elevated = 1,
    critical = 2,

    pub const default: PressureLevel = .normal;

    pub fn asStr(self: PressureLevel) []const u8 {
        return switch (self) {
            .normal => "normal",
            .elevated => "elevated",
            .critical => "critical",
        };
    }

    pub fn fromStr(s: []const u8) ?PressureLevel {
        if (std.mem.eql(u8, s, "normal")) return .normal;
        if (std.mem.eql(u8, s, "elevated")) return .elevated;
        if (std.mem.eql(u8, s, "critical")) return .critical;
        return null;
    }
};

pub const PressureResource = enum(u8) {
    cpu_io = 0,
    memory = 1,
    disk = 2,
};

pub const PressureAction = union(enum) {
    none,
    notify_and_backoff,
    freeze: ids.ProcId,
    kill: ids.ProcId,
    pause_non_critical_writes,

    pub fn eql(a: PressureAction, b: PressureAction) bool {
        if (@as(std.meta.Tag(PressureAction), a) != @as(std.meta.Tag(PressureAction), b)) return false;
        return switch (a) {
            .freeze => |p| p.eql(b.freeze),
            .kill => |p| p.eql(b.kill),
            else => true,
        };
    }
};

pub const ProcResourceUsage = struct {
    proc_id: ids.ProcId,
    rss_bytes: u64,
    cpu_permille: u32,
    focused: bool,
    paused: bool,
};

/// Deterministic Ring 0 host-pressure defense decision:
/// - `normal` -> `.none`
/// - `elevated` -> `.notify_and_backoff`
/// - `critical` + `disk` -> `.pause_non_critical_writes`
/// - `critical` + `cpu_io` -> freeze heaviest non-paused unfocused background `Proc` (fallback to heaviest non-paused)
/// - `critical` + `memory` -> kill heaviest unfocused background `Proc` ONLY (never auto-kills focused terminal)
pub fn decidePressureAction(
    level: PressureLevel,
    resource: PressureResource,
    notify_only: bool,
    procs: []const ProcResourceUsage,
) PressureAction {
    switch (level) {
        .normal => return .none,
        .elevated => return .notify_and_backoff,
        .critical => {
            if (notify_only) return .notify_and_backoff;
            switch (resource) {
                .disk => return .pause_non_critical_writes,
                .cpu_io => {
                    if (pickHeaviestCpu(procs, false)) |v| return .{ .freeze = v.proc_id };
                    if (pickHeaviestCpu(procs, true)) |v| return .{ .freeze = v.proc_id };
                    return .notify_and_backoff;
                },
                .memory => {
                    var best: ?ProcResourceUsage = null;
                    for (procs) |p| {
                        if (p.focused) continue;
                        if (best == null or
                            p.rss_bytes > best.?.rss_bytes or
                            (p.rss_bytes == best.?.rss_bytes and p.cpu_permille > best.?.cpu_permille))
                        {
                            best = p;
                        }
                    }
                    if (best) |v| return .{ .kill = v.proc_id };
                    return .notify_and_backoff;
                },
            }
        },
    }
}

fn pickHeaviestCpu(procs: []const ProcResourceUsage, allow_focused: bool) ?ProcResourceUsage {
    var best: ?ProcResourceUsage = null;
    for (procs) |p| {
        if (p.paused) continue;
        if (!allow_focused and p.focused) continue;
        if (best == null or
            p.cpu_permille > best.?.cpu_permille or
            (p.cpu_permille == best.?.cpu_permille and p.rss_bytes > best.?.rss_bytes))
        {
            best = p;
        }
    }
    return best;
}

test "SizeOwnerQueue decouples input and prevents SIGWINCH ping-pong" {
    const gpa = std.testing.allocator;

    const mac = ids.TerminalAttachmentId.fromBytes(@splat(1));
    const iphone = ids.TerminalAttachmentId.fromBytes(@splat(2));
    const viewer = ids.TerminalAttachmentId.fromBytes(@splat(3));
    const mac_size: terminal.PtySize = .{ .cols = 160, .rows = 48 };
    const phone_size: terminal.PtySize = .{ .cols = 52, .rows = 32 };

    var q: SizeOwnerQueue = .init(.default);
    defer q.deinit(gpa);

    try std.testing.expectError(error.Eperm, q.claim(gpa, viewer, false, .request, mac_size));

    const c1 = try q.claim(gpa, mac, true, .request, mac_size);
    try std.testing.expect(c1.snapshot.owner.?.eql(mac));
    try std.testing.expect(c1.snapshot.size.eql(mac_size));
    try std.testing.expect(c1.resized);

    const c2 = try q.claim(gpa, iphone, true, .request, phone_size);
    try std.testing.expect(c2.snapshot.owner.?.eql(mac));
    try std.testing.expect(c2.snapshot.size.eql(mac_size));
    try std.testing.expect(!c2.resized);

    const r1 = q.release(mac);
    try std.testing.expect(r1.snapshot.owner.?.eql(iphone));
    try std.testing.expect(r1.snapshot.size.eql(phone_size));
    try std.testing.expect(r1.resized);

    const c3 = try q.claim(gpa, mac, true, .take, mac_size);
    try std.testing.expect(c3.snapshot.owner.?.eql(mac));
    try std.testing.expect(c3.snapshot.size.eql(mac_size));
    try std.testing.expect(c3.resized);

    const r2 = q.release(mac);
    try std.testing.expectEqual(@as(?ids.TerminalAttachmentId, null), r2.snapshot.owner);
    try std.testing.expect(!r2.resized);
}

test "WaitGraph detects direct and transitive EDEADLK cycles atomically" {
    const gpa = std.testing.allocator;

    const a = ids.ProcId.fromBytes(@splat(1));
    const b = ids.ProcId.fromBytes(@splat(2));
    const c = ids.ProcId.fromBytes(@splat(3));
    var wg: WaitGraph = .empty;
    defer wg.deinit(gpa);

    try std.testing.expectError(error.Edeadlk, wg.registerWait(gpa, a, &.{a}));

    try wg.registerWait(gpa, a, &.{b});
    try wg.registerWait(gpa, b, &.{c});

    try std.testing.expectError(error.Edeadlk, wg.registerWait(gpa, c, &.{a}));

    wg.clearWaiter(gpa, b);
    try wg.registerWait(gpa, c, &.{a});

    wg.removeProc(gpa, a);
    try wg.registerWait(gpa, a, &.{c});
}

test "decidePressureAction protects focused interactive terminal" {
    const focused = ids.ProcId.fromBytes(@splat(1));
    const bg_heavy = ids.ProcId.fromBytes(@splat(2));
    const bg_light = ids.ProcId.fromBytes(@splat(3));
    const procs = [_]ProcResourceUsage{
        .{ .proc_id = focused, .rss_bytes = 4_000_000_000, .cpu_permille = 900, .focused = true, .paused = false },
        .{ .proc_id = bg_heavy, .rss_bytes = 2_000_000_000, .cpu_permille = 800, .focused = false, .paused = false },
        .{ .proc_id = bg_light, .rss_bytes = 200_000_000, .cpu_permille = 100, .focused = false, .paused = false },
    };

    try std.testing.expect(decidePressureAction(.critical, .memory, false, &procs).eql(.{ .kill = bg_heavy }));
    try std.testing.expect(decidePressureAction(.critical, .cpu_io, false, &procs).eql(.{ .freeze = bg_heavy }));
    try std.testing.expect(decidePressureAction(.critical, .disk, false, &procs).eql(.pause_non_critical_writes));
    try std.testing.expect(decidePressureAction(.critical, .memory, true, &procs).eql(.notify_and_backoff));
    try std.testing.expect(decidePressureAction(.critical, .memory, false, procs[0..1]).eql(.notify_and_backoff));
}
