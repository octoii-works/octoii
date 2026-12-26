//! Pure RFC-0005 planning. The caller projects and counts tokens for the
//! destination model. Planning never consumes input or advances history.
const std = @import("std");

fn percent(value: u64, rate: u8) u64 {
    return @intCast((@as(u128, value) * rate + 99) / 100);
}

pub const Limits = struct {
    shared: ?u64 = null,
    input: ?u64 = null,
    output: u64 = 0,
    margin: u64 = 0,
    threshold: u8 = 80,

    /// Native providers specify only their shared context window.
    pub fn forWindow(window: u32, threshold: u8) Limits {
        return .{
            .shared = window,
            .output = @min(4096, window / 4),
            .margin = @min(256, window / 64),
            .threshold = threshold,
        };
    }

    pub fn budget(self: Limits, fixed: u64) !Budget {
        if (self.threshold > 100 or self.threshold == 0) return error.InvalidThreshold;
        if (self.input == null and self.shared == null) return error.MissingLimit;
        var cap: u64 = self.input orelse std.math.maxInt(u64);
        if (self.shared) |window| cap = @min(cap, window -| self.output);
        const usable = cap -| self.margin;
        if (usable == 0) return error.NoInputBudget;
        if (fixed >= usable) return error.FixedCostTooLarge;
        return .{
            .usable = usable,
            .fixed = fixed,
            .trigger = fixed + percent(usable - fixed, self.threshold),
            .target = percent(usable, 20),
        };
    }
};

/// Each entry includes the response, all its calls, nested calls and results.
/// Exclude separately retained originals and all unconsumed inputs.
pub const Step = struct {
    through_seq: u64,
    tokens: u64,
    ends_turn: bool = false,
};

pub const Window = struct {
    /// Ordered newly eligible steps only. Never include an unpaired batch.
    steps: []const Step,
    /// Current task, latest guidance, queued inputs and other pinned material.
    required: u64 = 0,
    old_summary: u64 = 0,
    summary_reserve: u64,
    keep_turns: usize = 4,
    batch_open: bool = false,
    current_tokens: ?u64 = null,
};

pub const Mode = enum { automatic, manual, overflow };
pub const Range = struct {
    /// Summarize steps[0..count] together with the previous summary.
    count: usize,
    through_seq: u64,
    before: u64,
    projected: u64,
};

pub const Budget = struct {
    usable: u64,
    fixed: u64,
    trigger: u64,
    target: u64,

    /// Recheck with the actual summary and any newly queued input before send.
    pub fn check(self: Budget, total: u64) !void {
        if (total > self.usable) return error.InputTooLarge;
    }

    /// Null means automatic compaction is unnecessary or cooling down.
    /// The caller must hold one OverflowRetry per provider overflow episode.
    pub fn select(self: Budget, window: Window, mode: Mode, guard: GainGuard) !?Range {
        const base = try std.math.add(u64, self.fixed, window.required);
        if (window.batch_open) return error.BatchPending;
        var history: u64 = 0;
        var previous: ?u64 = null;
        for (window.steps) |step| {
            if (previous) |seq| if (step.through_seq <= seq) return error.InvalidStepOrder;
            previous = step.through_seq;
            history = try std.math.add(u64, history, step.tokens);
        }
        const before = window.current_tokens orelse try std.math.add(u64, try std.math.add(u64, base, history), window.old_summary);
        if (mode == .automatic) {
            if (before < self.trigger) return null;
            if (guard.streak >= 3) return error.LowGainLimit;
            if (!guard.ready(self, before)) {
                try self.check(before);
                return null;
            }
        }
        try self.check(base);
        if (window.steps.len == 0) return error.NoCompressibleSteps;
        const floor = try std.math.add(u64, base, window.summary_reserve);
        try self.check(floor);

        // Count the active turn even if it has no completed step yet.
        var keep_from = window.steps.len;
        var active_from = window.steps.len;
        while (active_from > 0 and !window.steps[active_from - 1].ends_turn) active_from -= 1;
        var turns: usize = 0;
        while (keep_from > 0 and turns < window.keep_turns) {
            if (window.steps[keep_from - 1].ends_turn) {
                turns += 1;
                if (turns == window.keep_turns) break;
            }
            keep_from -= 1;
        }

        // Prefer whole old turns. Release recent turns only as needed for
        // a viable request. Within the active turn cut at a step boundary.
        var left = history;
        for (window.steps, 1..) |step, count| {
            left -= step.tokens;
            if (left > self.usable - floor) continue;
            const projected = floor + left;
            if (mode == .overflow and projected >= before) continue;
            if (count < keep_from and projected > self.target) continue;
            if (!step.ends_turn and count < window.steps.len and
                (count <= active_from or projected > self.target)) continue;
            return .{ .count = count, .through_seq = step.through_seq, .before = before, .projected = projected };
        }
        return error.NoReduction;
    }
};

/// Keep one guard per turn and accounting basis. Record only after a confirmed
/// commit, measuring both sides with the same instructions and input boundary.
pub const GainGuard = struct {
    streak: u8 = 0,
    last_size: u64 = 0,

    pub fn record(self: *GainGuard, before: u64, after: u64) void {
        if (after < percent(before, 90)) {
            self.* = .{};
        } else {
            self.streak = @min(self.streak +| 1, 3);
            self.last_size = after;
        }
    }

    pub fn ready(self: GainGuard, budget: Budget, total: u64) bool {
        return self.streak == 0 or (self.streak < 3 and total -| self.last_size >= percent(budget.usable, 10));
    }
};

/// Preserve across replacement operation IDs. Only input overflow uses this.
pub const OverflowRetry = struct {
    state: enum { fresh, started, finished } = .fresh,

    pub fn begin(self: *OverflowRetry) !void {
        if (self.state != .fresh) return error.RepeatedOverflow;
        self.state = .started;
    }

    pub fn checkRetry(self: *OverflowRetry, budget: Budget, before: u64, after: u64) !void {
        if (self.state != .started) return error.InvalidRetry;
        self.state = .finished;
        if (after >= before) return error.NoReduction;
        try budget.check(after);
    }
};

pub const Summary = struct {
    Rules: []const Entry,
    Facts: []const Entry,
    Decisions: []const Entry,
    Progress: []const Entry,
    Pending: []const Entry,

    pub const Entry = struct {
        text: []const u8,
        sources: []const u64,
    };

    /// allowed is the strictly increasing set of committed sequence numbers
    /// from this thread's prior summary and selected sources, excluding pins.
    /// The result owns its strings. Call deinit on the returned Parsed value.
    pub fn parse(gpa: std.mem.Allocator, bytes: []const u8, allowed: []const u64, through_seq: u64) !std.json.Parsed(Summary) {
        if (bytes.len > 64 * 1024) return error.SummaryTooLarge;
        for (allowed, 0..) |seq, i| {
            if (seq == 0 or seq > through_seq or (i != 0 and seq <= allowed[i - 1])) return error.InvalidSources;
        }
        const parsed = try parseBounded(gpa, bytes, through_seq);
        errdefer parsed.deinit();
        inline for (@typeInfo(Summary).@"struct".field_names) |field| {
            for (@field(parsed.value, field)) |entry| {
                for (entry.sources) |seq| {
                    var lo: usize = 0;
                    var hi = allowed.len;
                    while (lo < hi) {
                        const mid = lo + (hi - lo) / 2;
                        if (allowed[mid] < seq) lo = mid + 1 else hi = mid;
                    }
                    if (lo == allowed.len or allowed[lo] != seq) return error.InvalidSource;
                }
            }
        }
        return parsed;
    }

    /// Check a previously committed summary before using its citations.
    /// A fork retains provenance even when the source rows are unavailable.
    pub fn parseBounded(gpa: std.mem.Allocator, bytes: []const u8, through_seq: u64) !std.json.Parsed(Summary) {
        if (bytes.len > 64 * 1024) return error.SummaryTooLarge;
        try checkShape(gpa, bytes);
        const parsed = try std.json.parseFromSlice(Summary, gpa, bytes, .{ .allocate = .alloc_always });
        errdefer parsed.deinit();
        inline for (@typeInfo(Summary).@"struct".field_names) |field| {
            for (@field(parsed.value, field)) |entry| {
                if (entry.text.len > 4096) return error.SummaryTooLarge;
                for (entry.sources) |seq| if (seq == 0 or seq > through_seq) return error.InvalidSource;
            }
        }
        return parsed;
    }

    // Bound collection sizes before typed decoding allocates their storage.
    fn checkShape(gpa: std.mem.Allocator, bytes: []const u8) !void {
        var scanner = std.json.Scanner.initCompleteInput(gpa, bytes);
        defer scanner.deinit();
        var depth: usize = 0;
        var entries: usize = 0;
        var refs: usize = 0;
        var seen_array = false;
        while (true) {
            const token = try scanner.next();
            switch (token) {
                .object_begin, .array_begin => {
                    depth += 1;
                    if (depth > 4 or (depth % 2 == 0) != (token == .array_begin)) return error.InvalidSummary;
                    // Only sources may be an array in an entry. Zig's JSON
                    // decoder also accepts byte arrays for string slices.
                    if (depth == 4) {
                        if (seen_array) return error.InvalidSummary;
                        seen_array = true;
                    }
                    if (depth == 3) {
                        entries += 1;
                        if (entries > 256) return error.SummaryTooLarge;
                        refs = 0;
                        seen_array = false;
                    }
                },
                .object_end, .array_end => depth -= 1,
                .number => {
                    if (depth != 4) return error.InvalidSummary;
                    refs += 1;
                    if (refs > 32) return error.SummaryTooLarge;
                },
                .end_of_document => return,
                else => if (depth == 4) return error.InvalidSource,
            }
        }
    }
};

const testing = std.testing;

test "shared and independent limits, rounding and exhausted budgets" {
    const limits: Limits = .{ .shared = 130000, .input = 101000, .output = 20000, .margin = 1000 };
    const budget = try limits.budget(10000);
    try testing.expectEqual(100000, budget.usable);
    try testing.expectEqual(82000, budget.trigger);
    try testing.expectEqual(20000, budget.target);
    try testing.expectEqual(85000, (try limits.budget(25000)).trigger);
    try testing.expectEqual(81, (try (Limits{ .input = 101, .output = 999 }).budget(0)).trigger);
    try testing.expectEqual(80, (try (Limits{ .shared = 100, .output = 20 }).budget(0)).usable);
    try testing.expectError(error.NoInputBudget, (Limits{ .shared = 1, .output = 2 }).budget(0));
    try testing.expectError(error.FixedCostTooLarge, limits.budget(100000));
    try testing.expectError(error.MissingLimit, (Limits{}).budget(0));
    const max = std.math.maxInt(u64);
    try testing.expectEqual(max, (try (Limits{ .input = max, .threshold = 100 }).budget(0)).trigger);
}

test "trigger includes pinned input and prior summary and never consumes them" {
    const budget = try (Limits{ .input = 100000 }).budget(10000);
    var window: Window = .{
        .steps = &.{.{ .through_seq = 50, .tokens = 70000 }},
        .old_summary = 1000,
        .required = 999,
        .summary_reserve = 500,
    };
    try testing.expect(try budget.select(window, .automatic, .{}) == null);
    try testing.expectEqual(81999, (try budget.select(window, .manual, .{})).?.before);
    window.required += 1;
    const range = (try budget.select(window, .automatic, .{})).?;
    try testing.expectEqual(82000, range.before);
    try testing.expectEqual(11500, range.projected);
    try testing.expectEqual(50, range.through_seq);
    window.batch_open = true;
    try testing.expectError(error.BatchPending, budget.select(window, .manual, .{}));
    window.batch_open = false;
    window.required = 90001;
    try testing.expectError(error.InputTooLarge, budget.select(window, .manual, .{}));
    window.required = std.math.maxInt(u64);
    try testing.expectError(error.Overflow, budget.select(window, .manual, .{}));
}

test "release oldest turns first then cut a long active turn between complete steps" {
    const budget = try (Limits{ .input = 100 }).budget(5);
    const steps = [_]Step{
        .{ .through_seq = 2, .tokens = 20 },
        .{ .through_seq = 4, .tokens = 30, .ends_turn = true },
        .{ .through_seq = 8, .tokens = 35, .ends_turn = true },
        .{ .through_seq = 10, .tokens = 10 },
        .{ .through_seq = 15, .tokens = 5 },
    };
    var window: Window = .{ .steps = &steps, .summary_reserve = 5, .keep_turns = 2 };
    try testing.expectEqual(2, (try budget.select(window, .automatic, .{})).?.count);
    window.required = 41;
    try testing.expectEqual(3, (try budget.select(window, .automatic, .{})).?.count);
    window = .{ .steps = steps[3..], .summary_reserve = 5 };
    try testing.expectEqual(10, (try budget.select(window, .manual, .{})).?.through_seq);
    window.steps = &.{ steps[0], steps[0] };
    try testing.expectError(error.InvalidStepOrder, budget.select(window, .manual, .{}));
    window.steps = &.{};
    try testing.expectError(error.NoCompressibleSteps, budget.select(window, .manual, .{}));
}

test "low gain waits for net growth, stops at three and cannot bypass the limit" {
    const budget = try (Limits{ .input = 100 }).budget(0);
    var guard: GainGuard = .{};
    guard.record(100, 90);
    try testing.expect(!guard.ready(budget, 99));
    try testing.expect(guard.ready(budget, 100));
    guard.record(110, 102);
    const window: Window = .{ .steps = &.{.{ .through_seq = 10, .tokens = 103 }}, .summary_reserve = 5 };
    try testing.expectError(error.InputTooLarge, budget.select(window, .automatic, guard));
    guard.record(120, 108);
    try testing.expectError(error.LowGainLimit, budget.select(window, .automatic, guard));
    try testing.expect(try budget.select(window, .manual, guard) != null);
    guard.record(100, 89);
    try testing.expectEqual(0, guard.streak);
}

test "provider input overflow permits only one smaller, in-budget retry" {
    const budget = try (Limits{ .input = 100 }).budget(0);
    var retry: OverflowRetry = .{};
    try retry.begin();
    try retry.checkRetry(budget, 110, 100);
    try testing.expectError(error.RepeatedOverflow, retry.begin());
    try testing.expectError(error.InvalidRetry, retry.checkRetry(budget, 110, 100));
    var failed: OverflowRetry = .{};
    try failed.begin();
    try testing.expectError(error.NoReduction, failed.checkRetry(budget, 90, 90));
    try testing.expectError(error.RepeatedOverflow, failed.begin());
}

const fixture =
    \\{"Rules":[],"Facts":[{"text":"ready","sources":[42,50]}],"Decisions":[],"Progress":[],"Pending":[]}
;

fn parseOwned(gpa: std.mem.Allocator) !void {
    var bytes = fixture.*;
    const parsed = try Summary.parse(gpa, &bytes, &.{ 42, 50 }, 50);
    defer parsed.deinit();
    @memset(&bytes, 0);
    try testing.expectEqualStrings("ready", parsed.value.Facts[0].text);
}

test "summary owns all five fields and checks committed source membership" {
    try testing.checkAllAllocationFailures(testing.allocator, parseOwned, .{});
    try testing.expectError(error.InvalidSource, Summary.parse(testing.allocator, fixture, &.{50}, 50));
    try testing.expectError(error.InvalidSources, Summary.parse(testing.allocator, fixture, &.{ 42, 50 }, 49));
    try testing.expectError(error.MissingField, Summary.parse(testing.allocator, "{}", &.{}, 50));
    try testing.expectError(error.InvalidSummary, Summary.parse(testing.allocator, "[[[[[]]]]]", &.{}, 50));
    const large: [65537]u8 = @splat(' ');
    try testing.expectError(error.SummaryTooLarge, Summary.parse(testing.allocator, &large, &.{}, 50));
}

test "summary rejects byte arrays as text, duplicate keys and unexpected fields" {
    const invalid =
        \\{"Rules":[],"Facts":[{"text":[255],"sources":[]}],"Decisions":[],"Progress":[],"Pending":[]}
    ;
    try testing.expectError(error.InvalidSummary, Summary.parse(testing.allocator, invalid, &.{}, 50));
    try testing.expectError(error.DuplicateField, Summary.parse(testing.allocator, "{\"Rules\":[],\"Rules\":[]}", &.{}, 50));
    try testing.expectError(error.UnknownField, Summary.parse(testing.allocator, "{\"Extra\":[]}", &.{}, 50));
}

test "fuzz bounded summary decoder" {
    try testing.fuzz({}, struct {
        fn check(_: void, smith: *testing.Smith) !void {
            var bytes: [1024]u8 = undefined;
            const parsed = Summary.parse(testing.allocator, bytes[0..smith.slice(&bytes)], &.{ 42, 50 }, 50) catch |err| switch (err) {
                error.OutOfMemory => return err,
                else => return,
            };
            parsed.deinit();
        }
    }.check, .{});
}

test "shared window reserves are bounded and deducted exactly once" {
    const large = Limits.forWindow(128000, 80);
    try std.testing.expectEqual(123648, (try large.budget(512)).usable);
    const small = Limits.forWindow(4096, 75);
    try std.testing.expectEqual(3008, (try small.budget(0)).usable);
    try std.testing.expectEqual(2256, (try small.budget(0)).trigger);
}

test "committed provenance must use positive IDs within the covered boundary" {
    const zero =
        \\{"Rules":[],"Facts":[],"Decisions":[],"Progress":[],"Pending":[{"text":"task","sources":[0]}]}
    ;
    try testing.expectError(error.InvalidSource, Summary.parseBounded(testing.allocator, zero, 10));
    try testing.expectError(error.InvalidSources, Summary.parse(testing.allocator, zero, &.{0}, 10));
    try testing.expectError(error.InvalidSource, Summary.parseBounded(testing.allocator, fixture, 49));
    const prior = try Summary.parseBounded(testing.allocator, fixture, 50);
    defer prior.deinit();
    try testing.expectEqualSlices(u64, &.{ 42, 50 }, prior.value.Facts[0].sources);
}
