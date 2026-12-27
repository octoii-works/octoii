//! Request planning for authorized memory and native hosts. Provider token accounting is injected.
const std = @import("std");
const core = @import("thread.zig");
const ctx = @import("context.zig");
const files = @import("instructions.zig");
const Allocator = std.mem.Allocator;

pub const Material = struct {
    rules: []const files.Instruction,
    skills: files.Index,

    /// Freeze the exact directory rules and skill catalogue shown to the model.
    pub fn discover(arena: Allocator, roots: files.Roots, directories: []const []const u8) !Material {
        return .{
            .rules = try files.discover(arena, roots, directories),
            .skills = try files.indexSkills(arena, roots),
        };
    }

    pub fn discoverNative(arena: Allocator, io: std.Io, roots: files.NativeRoots, directories: []const []const u8) !Material {
        return .{
            .rules = try roots.rules(arena, io, directories),
            .skills = try roots.skills(arena, io),
        };
    }

    /// Replace the visible catalogue only after every source validated.
    /// Keep the old arena alive until this returns successfully.
    pub fn reloadNative(self: *Material, arena: Allocator, io: std.Io, roots: files.NativeRoots, directories: []const []const u8) !void {
        const fresh = try discoverNative(arena, io, roots, directories);
        if (fresh.skills.incomplete.count() != 0) return error.IncompleteSkills;
        self.* = fresh;
    }

    fn changed(self: Material, path: []const u8, current: []const files.Instruction) ?files.Source {
        for (current) |item| if (!item.source.seen(self.rules)) return item.source;
        for (self.rules) |item| if (item.applies(path) and !item.source.seen(current)) return item.source;
        return null;
    }

    /// Scope project instructions by the actual target, including writes
    /// through an absolute path or a symlink. Outside files have no project
    /// subdirectory rules. The default instructions remain in scope.
    pub fn instructionPath(arena: Allocator, io: std.Io, roots: files.NativeRoots, path: []const u8) ![]const u8 {
        const root = try roots.project.realPathFileAlloc(io, ".", arena);
        const target = roots.project.realPathFileAlloc(io, path, arena) catch |err| switch (err) {
            error.FileNotFound => blk: {
                const dir = try roots.project.realPathFileAlloc(io, std.fs.path.dirnamePosix(path) orelse ".", arena);
                break :blk try std.fs.path.join(arena, &.{ dir, std.fs.path.basenamePosix(path) });
            },
            else => return err,
        };
        if (std.mem.eql(u8, root, "/")) return target[1..];
        if (target.len <= root.len or target[root.len] != '/' or !std.mem.startsWith(u8, target, root)) return ".";
        return target[root.len + 1 ..];
    }

    /// Return the triggering source so the host can explain a blocked action.
    pub fn changedNative(self: Material, arena: Allocator, io: std.Io, roots: files.NativeRoots, action: core.Action) !?files.Source {
        const path = switch (action) {
            .edit => |a| a.path,
            .write => |a| a.path,
            else => return null,
        };
        const scoped = try instructionPath(arena, io, roots, path);
        return self.changed(scoped, try roots.rules(arena, io, &.{std.fs.path.dirnamePosix(scoped) orelse "."}));
    }

    /// Use immediately before dispatching a direct or nested file mutation.
    /// Return a failed tool result for new instructions, then replan.
    pub fn checkWrite(self: Material, arena: Allocator, roots: files.Roots, action: core.Action) !void {
        const path = switch (action) {
            .edit => |a| a.path,
            .write => |a| a.path,
            else => return,
        };
        const dir = std.fs.path.dirnamePosix(path) orelse ".";
        const current = try files.discover(arena, roots, &.{dir});
        if (self.changed(path, current) != null) return error.InstructionsChanged;
    }
};

pub const Cost = struct {
    seq: u64,
    tokens: u64,
};

pub const Plan = struct {
    budget: ctx.Budget,
    window: ctx.Window,
    compact: ?ctx.Range,
};

/// Costs follow the current request's message order. Fixed tokens include
/// the rendered Material, system text, tool schemas and protocol overhead.
pub fn plan(arena: Allocator, t: *const core.Thread, costs: []const Cost, limits: ctx.Limits, fixed: u64, summary_reserve: u64, guard: ctx.GainGuard) !Plan {
    if (t.phase != .model_request) return error.NoModelRequest;
    if (t.context_state.through_seq != 0) return error.UseCompactionProjection;
    if (costs.len != t.history.items.len) return error.MissingCost;
    const budget = try limits.budget(fixed);
    var steps: std.ArrayList(ctx.Step) = .empty;
    var receipt: usize = 0;
    var last_turn: u64 = 0;
    var previous: u64 = 0;
    var running: u64 = 0;
    var pinned: u64 = 0;
    for (t.history.items, costs, 1..) |message, cost, seq| {
        if (cost.seq <= previous) return error.InvalidStepOrder;
        if (message == .user) {
            const turn = @backingInt(try t.inputTurn(seq, message.user.id, &receipt));
            if (last_turn != 0 and turn != last_turn) {
                try steps.append(arena, .{ .through_seq = previous, .tokens = running, .ends_turn = true });
                running = 0;
            }
            last_turn = turn;
        }
        previous = cost.seq;
        if (last_turn == t.turn and message == .user) {
            pinned = try std.math.add(u64, pinned, cost.tokens);
            continue;
        }
        running = try std.math.add(u64, running, cost.tokens);
        if (last_turn == t.turn and message == .result and message.result.batch_end) {
            try steps.append(arena, .{ .through_seq = cost.seq, .tokens = running });
            running = 0;
        }
    }
    const window: ctx.Window = .{ .steps = steps.items, .required = try std.math.add(u64, pinned, running), .summary_reserve = summary_reserve };
    const compact = budget.select(window, .automatic, guard) catch |err| switch (err) {
        error.NoCompressibleSteps => null,
        else => return err,
    };
    return .{ .budget = budget, .window = window, .compact = compact };
}

test "changed directory rules prevent writes without changing the workspace" {
    const gpa = std.testing.allocator;
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    const arena = scratch.allocator();
    var ws: @import("workspace.zig").Workspace = .{};
    defer ws.deinit(gpa);
    const roots: files.Roots = .{ .project = &ws };
    try ws.put(gpa, "AGENTS.md", "Root instructions");
    try ws.put(gpa, "src/AGENTS.md", "Check generated code");
    const action: core.Action = .{ .write = .{ .path = "src/a", .condition = .missing, .content = "test" } };
    const initial = try Material.discover(arena, roots, &.{});
    try std.testing.expectError(error.InstructionsChanged, initial.checkWrite(arena, roots, action));
    const prepared = try Material.discover(arena, roots, &.{"src"});
    try prepared.checkWrite(arena, roots, action);
    try ws.put(gpa, "src/AGENTS.md", "New rule");
    try std.testing.expectError(error.InstructionsChanged, prepared.checkWrite(arena, roots, action));
    try std.testing.expectError(error.FileNotFound, ws.read("src/a"));
}

test "budget uses completed batches, preserving steering and the current task" {
    const gpa = std.testing.allocator;
    var scratch = std.heap.ArenaAllocator.init(gpa);
    defer scratch.deinit();
    var t = try core.Thread.init(gpa, core.ThreadId.fromU128(1));
    defer t.deinit();
    const ticket = (try t.prompt(0, .{ .id = core.InputId.fromU64(1), .text = "inspect" }))[1].model.ticket;
    const call = @import("model.zig").Call{ .name = "read", .arguments = "{\"path\":\"a\"}" };
    const effects = try t.step(.{ .now_ms = 1, .data = .{ .result = .{ .model_response = .{ .ticket = ticket, .value = .{ .calls = &.{ call, call } } } } } });
    const first = effects[0].tool.ticket;
    const second = effects[1].tool.ticket;
    _ = try t.prompt(2, .{ .id = core.InputId.fromU64(2), .text = "focus" });
    _ = try t.step(.{ .now_ms = 3, .data = .{ .result = .{ .tool_result = .{ .ticket = first, .value = .{ .outcome = .ok } } } } });
    _ = try t.step(.{ .now_ms = 4, .data = .{ .result = .{ .tool_result = .{ .ticket = second, .value = .{ .outcome = .ok } } } } });
    var costs: [6]Cost = undefined;
    for (&costs, 1..) |*cost, i| cost.* = .{ .seq = i, .tokens = 15 };
    const result = try plan(scratch.allocator(), &t, &costs, .{ .input = 100 }, 5, 5, .{});
    try std.testing.expectEqual(30, result.window.required);
    try std.testing.expectEqual(1, result.window.steps.len);
    try std.testing.expectEqual(5, result.compact.?.through_seq);
}

test "native write rechecks the applicable subtree and failed reload preserves the snapshot" {
    if (@import("builtin").os.tag == .wasi) return error.SkipZigTest;
    const io = std.testing.io;
    var project = std.testing.tmpDir(.{});
    defer project.cleanup();
    var scratch = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer scratch.deinit();
    const arena = scratch.allocator();
    const roots: files.NativeRoots = .{ .project = project.dir };
    try project.dir.createDirPath(io, "src");
    try project.dir.writeFile(io, .{ .sub_path = "AGENTS.md", .data = "root" });
    var original = try Material.discoverNative(arena, io, roots, &.{});
    const action: core.Action = .{ .write = .{ .path = "src/main", .condition = .missing, .content = "data" } };
    try std.testing.expect(try original.changedNative(arena, io, roots, action) == null);
    try project.dir.writeFile(io, .{ .sub_path = "src/AGENTS.md", .data = "child" });
    const change = (try original.changedNative(arena, io, roots, action)).?;
    try std.testing.expectEqualStrings("src/AGENTS.md", change.path);
    try original.reloadNative(arena, io, roots, &.{"src"});
    try std.testing.expect(try original.changedNative(arena, io, roots, action) == null);
    try project.dir.writeFile(io, .{ .sub_path = "src/AGENTS.md", .data = "changed" });
    try project.dir.createDirPath(io, ".agents/skills/fail");
    try project.dir.writeFile(io, .{ .sub_path = ".agents/skills/fail/SKILL.md", .data = "invalid" });
    try std.testing.expectError(error.IncompleteSkills, original.reloadNative(arena, io, roots, &.{"src"}));
    try std.testing.expectEqualStrings("child", original.rules[1].text);
}
