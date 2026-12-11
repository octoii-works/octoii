//! RFC-0005: Pure multi-terminal logical layout engine (`Session -> Tab[] -> SplitTree`)
//! with strict invariants, mobile flat-pane projection, and validated JSON metadata persistence.

const std = @import("std");
const core = @import("../core/root.zig");

pub const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_RATIO_PERMILLE: u16 = 500;
pub const MIN_RATIO_PERMILLE: u16 = 100;
pub const MAX_RATIO_PERMILLE: u16 = 900;
pub const MAX_LAYOUT_JSON_BYTES: usize = 1024 * 1024;
pub const MAX_SPLIT_DEPTH: usize = 32;

pub const LayoutError = error{
    InvalidSchemaVersion,
    InvalidRatio,
    InvalidId,
    DuplicateId,
    InvalidActiveTab,
    InvalidActivePane,
    InvalidZoomedPane,
    TabNotFound,
    PaneNotFound,
    NotSplit,
    IndexOutOfBounds,
    DepthExceeded,
    IdOverflow,
    PayloadTooLarge,
    InvalidJson,
    OutOfMemory,
};

pub const TabId = enum(u64) {
    _,

    pub fn init(id: u64) TabId {
        return @fromBackingInt(id);
    }

    pub fn raw(self: TabId) u64 {
        return @backingInt(self);
    }

    pub fn format(self: TabId, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.print("tab-{d}", .{self.raw()});
    }
};

pub const PaneId = enum(u64) {
    _,

    pub fn init(id: u64) PaneId {
        return @fromBackingInt(id);
    }

    pub fn raw(self: PaneId) u64 {
        return @backingInt(self);
    }

    pub fn format(self: PaneId, w: *std.Io.Writer) std.Io.Writer.Error!void {
        try w.print("pane-{d}", .{self.raw()});
    }
};

pub const SplitAxis = enum(u8) {
    horizontal = 0,
    vertical = 1,

    pub fn asStr(self: SplitAxis) []const u8 {
        return switch (self) {
            .horizontal => "horizontal",
            .vertical => "vertical",
        };
    }

    pub fn fromStr(s: []const u8) ?SplitAxis {
        if (std.mem.eql(u8, s, "horizontal")) return .horizontal;
        if (std.mem.eql(u8, s, "vertical")) return .vertical;
        return null;
    }
};

pub const PaneLeaf = struct {
    pane_id: PaneId,
    proc_id: core.ProcId,
};

pub const SplitNode = union(enum) {
    pane: PaneLeaf,
    split: struct {
        axis: SplitAxis,
        ratio_permille: u16 = DEFAULT_RATIO_PERMILLE,
        first: *SplitNode,
        second: *SplitNode,
    },

    pub fn destroy(self: *SplitNode, gpa: std.mem.Allocator) void {
        switch (self.*) {
            .pane => {},
            .split => |s| {
                s.first.destroy(gpa);
                s.second.destroy(gpa);
            },
        }
        gpa.destroy(self);
    }

    pub fn firstLeaf(self: *const SplitNode) PaneLeaf {
        return switch (self.*) {
            .pane => |p| p,
            .split => |s| s.first.firstLeaf(),
        };
    }

    pub fn containsPane(self: *const SplitNode, pane_id: PaneId) bool {
        return switch (self.*) {
            .pane => |p| p.pane_id == pane_id,
            .split => |s| s.first.containsPane(pane_id) or s.second.containsPane(pane_id),
        };
    }

    fn collectLeaves(self: *const SplitNode, gpa: std.mem.Allocator, out: *std.ArrayList(PaneLeaf)) std.mem.Allocator.Error!void {
        switch (self.*) {
            .pane => |p| try out.append(gpa, p),
            .split => |s| {
                try s.first.collectLeaves(gpa, out);
                try s.second.collectLeaves(gpa, out);
            },
        }
    }

    fn findPaneDepth(self: *const SplitNode, pane_id: PaneId, depth: usize) ?usize {
        return switch (self.*) {
            .pane => |p| if (p.pane_id == pane_id) depth else null,
            .split => |s| s.first.findPaneDepth(pane_id, depth + 1) orelse s.second.findPaneDepth(pane_id, depth + 1),
        };
    }

    fn findPanePtr(self: *SplitNode, pane_id: PaneId) ?*SplitNode {
        return switch (self.*) {
            .pane => |p| if (p.pane_id == pane_id) self else null,
            .split => |s| s.first.findPanePtr(pane_id) orelse s.second.findPanePtr(pane_id),
        };
    }

    fn findParentSplitOf(self: *SplitNode, pane_id: PaneId) ?*SplitNode {
        switch (self.*) {
            .pane => return null,
            .split => |s| {
                if ((s.first.* == .pane and s.first.pane.pane_id == pane_id) or
                    (s.second.* == .pane and s.second.pane.pane_id == pane_id))
                {
                    return self;
                }
                return s.first.findParentSplitOf(pane_id) orelse s.second.findParentSplitOf(pane_id);
            },
        }
    }

    fn findProcPane(self: *const SplitNode, proc_id: core.ProcId) ?PaneId {
        return switch (self.*) {
            .pane => |p| if (p.proc_id.eql(proc_id)) p.pane_id else null,
            .split => |s| s.first.findProcPane(proc_id) orelse s.second.findProcPane(proc_id),
        };
    }
};

pub const TabLayout = struct {
    id: TabId,
    title: []const u8,
    root: *SplitNode,
    active_pane: PaneId,
    zoomed_pane: ?PaneId = null,

    pub fn deinit(self: *TabLayout, gpa: std.mem.Allocator) void {
        gpa.free(self.title);
        self.root.destroy(gpa);
        self.* = undefined;
    }

    /// Mobile flat projection: returns all leaf panes in deterministic left-to-right / top-to-bottom order.
    pub fn flattenPanes(self: *const TabLayout, gpa: std.mem.Allocator) std.mem.Allocator.Error![]PaneLeaf {
        var out: std.ArrayList(PaneLeaf) = .empty;
        errdefer out.deinit(gpa);
        try self.root.collectLeaves(gpa, &out);
        return try out.toOwnedSlice(gpa);
    }
};

pub const OpenTabResult = struct {
    tab_id: TabId,
    pane_id: PaneId,
};

pub const SessionLayout = struct {
    schema_version: u32 = SCHEMA_VERSION,
    session_id: core.SessionId,
    tabs: std.ArrayList(TabLayout) = .empty,
    active_tab: ?TabId = null,
    next_tab_id: u64 = 1,
    next_pane_id: u64 = 1,

    pub fn init(session_id: core.SessionId) SessionLayout {
        return .{
            .schema_version = SCHEMA_VERSION,
            .session_id = session_id,
            .tabs = .empty,
            .active_tab = null,
            .next_tab_id = 1,
            .next_pane_id = 1,
        };
    }

    pub fn deinit(self: *SessionLayout, gpa: std.mem.Allocator) void {
        for (self.tabs.items) |*tab| tab.deinit(gpa);
        self.tabs.deinit(gpa);
        self.* = undefined;
    }

    pub fn openTab(
        self: *SessionLayout,
        gpa: std.mem.Allocator,
        title: []const u8,
        proc_id: core.ProcId,
    ) LayoutError!OpenTabResult {
        if (self.next_tab_id == 0 or self.next_pane_id == 0) return error.InvalidId;
        const next_tab_after = std.math.add(u64, self.next_tab_id, 1) catch return error.IdOverflow;
        const next_pane_after = std.math.add(u64, self.next_pane_id, 1) catch return error.IdOverflow;
        if (next_tab_after == std.math.maxInt(u64) or next_pane_after == std.math.maxInt(u64)) {
            return error.IdOverflow;
        }

        const tab_id = TabId.init(self.next_tab_id);
        const pane_id = PaneId.init(self.next_pane_id);

        const title_copy = try gpa.dupe(u8, title);
        errdefer gpa.free(title_copy);

        const root = try gpa.create(SplitNode);
        errdefer gpa.destroy(root);
        root.* = .{ .pane = .{ .pane_id = pane_id, .proc_id = proc_id } };

        try self.tabs.append(gpa, .{
            .id = tab_id,
            .title = title_copy,
            .root = root,
            .active_pane = pane_id,
            .zoomed_pane = null,
        });

        self.next_tab_id = next_tab_after;
        self.next_pane_id = next_pane_after;
        self.active_tab = tab_id;

        return .{ .tab_id = tab_id, .pane_id = pane_id };
    }

    pub fn closeTab(self: *SessionLayout, gpa: std.mem.Allocator, tab_id: TabId) LayoutError!void {
        const idx = self.findTabIndex(tab_id) orelse return error.TabNotFound;
        var removed = self.tabs.orderedRemove(idx);
        removed.deinit(gpa);

        if (self.tabs.items.len == 0) {
            self.active_tab = null;
        } else if (self.active_tab == tab_id) {
            const fallback_idx = @min(idx, self.tabs.items.len - 1);
            self.active_tab = self.tabs.items[fallback_idx].id;
        }
    }

    pub fn renameTab(
        self: *SessionLayout,
        gpa: std.mem.Allocator,
        tab_id: TabId,
        new_title: []const u8,
    ) LayoutError!void {
        const idx = self.findTabIndex(tab_id) orelse return error.TabNotFound;
        const copy = try gpa.dupe(u8, new_title);
        gpa.free(self.tabs.items[idx].title);
        self.tabs.items[idx].title = copy;
    }

    pub fn focusTab(self: *SessionLayout, tab_id: TabId) LayoutError!void {
        if (self.findTabIndex(tab_id) == null) return error.TabNotFound;
        self.active_tab = tab_id;
    }

    pub fn reorderTab(self: *SessionLayout, tab_id: TabId, new_index: usize) LayoutError!void {
        if (new_index >= self.tabs.items.len) return error.IndexOutOfBounds;
        const old_index = self.findTabIndex(tab_id) orelse return error.TabNotFound;
        if (old_index == new_index) return;
        const tab = self.tabs.orderedRemove(old_index);
        self.tabs.insertAssumeCapacity(new_index, tab);
    }

    pub fn splitPane(
        self: *SessionLayout,
        gpa: std.mem.Allocator,
        target_pane: PaneId,
        axis: SplitAxis,
        ratio_permille: u16,
        new_proc_id: core.ProcId,
    ) LayoutError!PaneId {
        if (ratio_permille < MIN_RATIO_PERMILLE or ratio_permille > MAX_RATIO_PERMILLE) {
            return error.InvalidRatio;
        }
        if (self.next_pane_id == 0) return error.InvalidId;
        const next_pane_after = std.math.add(u64, self.next_pane_id, 1) catch return error.IdOverflow;
        if (next_pane_after == std.math.maxInt(u64)) return error.IdOverflow;

        const tab_idx = self.findTabContainingPane(target_pane) orelse return error.PaneNotFound;
        const tab = &self.tabs.items[tab_idx];
        const depth = tab.root.findPaneDepth(target_pane, 0) orelse return error.PaneNotFound;
        if (depth >= MAX_SPLIT_DEPTH) return error.DepthExceeded;

        const target_node = tab.root.findPanePtr(target_pane) orelse return error.PaneNotFound;
        const existing_leaf = target_node.pane;

        const new_pane_id = PaneId.init(self.next_pane_id);

        const first_child = try gpa.create(SplitNode);
        errdefer gpa.destroy(first_child);
        first_child.* = .{ .pane = existing_leaf };

        const second_child = try gpa.create(SplitNode);
        errdefer gpa.destroy(second_child);
        second_child.* = .{ .pane = .{ .pane_id = new_pane_id, .proc_id = new_proc_id } };

        target_node.* = .{
            .split = .{
                .axis = axis,
                .ratio_permille = ratio_permille,
                .first = first_child,
                .second = second_child,
            },
        };

        self.next_pane_id = next_pane_after;
        tab.active_pane = new_pane_id;
        tab.zoomed_pane = null;
        self.active_tab = tab.id;
        return new_pane_id;
    }

    pub fn closePane(self: *SessionLayout, gpa: std.mem.Allocator, target_pane: PaneId) LayoutError!void {
        const tab_idx = self.findTabContainingPane(target_pane) orelse return error.PaneNotFound;
        const tab = &self.tabs.items[tab_idx];

        if (tab.root.* == .pane and tab.root.pane.pane_id == target_pane) {
            try self.closeTab(gpa, tab.id);
            return;
        }

        const parent_node = tab.root.findParentSplitOf(target_pane) orelse return error.PaneNotFound;
        const s = parent_node.split;

        const sibling: *SplitNode = if (s.first.* == .pane and s.first.pane.pane_id == target_pane) blk: {
            gpa.destroy(s.first);
            break :blk s.second;
        } else blk: {
            gpa.destroy(s.second);
            break :blk s.first;
        };

        // Promote sibling value into `parent_node` and free the old sibling shell node.
        const promoted = sibling.*;
        gpa.destroy(sibling);
        parent_node.* = promoted;

        if (tab.zoomed_pane == target_pane) {
            tab.zoomed_pane = null;
        }
        if (tab.active_pane == target_pane) {
            tab.active_pane = parent_node.firstLeaf().pane_id;
        }
    }

    pub fn focusPane(self: *SessionLayout, pane_id: PaneId) LayoutError!void {
        const tab_idx = self.findTabContainingPane(pane_id) orelse return error.PaneNotFound;
        self.tabs.items[tab_idx].active_pane = pane_id;
        self.active_tab = self.tabs.items[tab_idx].id;
    }

    pub fn resizeSplit(
        self: *SessionLayout,
        target_pane: PaneId,
        ratio_permille: u16,
    ) LayoutError!void {
        if (ratio_permille < MIN_RATIO_PERMILLE or ratio_permille > MAX_RATIO_PERMILLE) {
            return error.InvalidRatio;
        }
        const tab_idx = self.findTabContainingPane(target_pane) orelse return error.PaneNotFound;
        const parent = self.tabs.items[tab_idx].root.findParentSplitOf(target_pane) orelse return error.NotSplit;
        parent.split.ratio_permille = ratio_permille;
    }

    pub fn toggleZoom(self: *SessionLayout, pane_id: PaneId) LayoutError!bool {
        const tab_idx = self.findTabContainingPane(pane_id) orelse return error.PaneNotFound;
        const tab = &self.tabs.items[tab_idx];
        if (tab.zoomed_pane == pane_id) {
            tab.zoomed_pane = null;
            return false;
        }
        tab.zoomed_pane = pane_id;
        tab.active_pane = pane_id;
        self.active_tab = tab.id;
        return true;
    }

    /// Removes all panes bound to `proc_id`, promoting siblings and closing emptied tabs.
    /// Returns the number of panes removed.
    pub fn removeProc(self: *SessionLayout, gpa: std.mem.Allocator, proc_id: core.ProcId) usize {
        var removed: usize = 0;
        while (self.findPaneByProc(proc_id)) |pane_id| {
            self.closePane(gpa, pane_id) catch break;
            removed += 1;
        }
        return removed;
    }

    pub fn validate(self: *const SessionLayout, gpa: std.mem.Allocator) LayoutError!void {
        if (self.schema_version != SCHEMA_VERSION) return error.InvalidSchemaVersion;
        if (self.next_tab_id == 0 or self.next_pane_id == 0) return error.InvalidId;
        if (self.next_tab_id == std.math.maxInt(u64) or self.next_pane_id == std.math.maxInt(u64)) {
            return error.IdOverflow;
        }

        var seen_tabs: std.AutoHashMapUnmanaged(u64, void) = .empty;
        defer seen_tabs.deinit(gpa);
        var seen_panes: std.AutoHashMapUnmanaged(u64, void) = .empty;
        defer seen_panes.deinit(gpa);

        var active_tab_found = false;
        for (self.tabs.items) |tab| {
            const tid = tab.id.raw();
            if (tid == 0 or tid >= self.next_tab_id) return error.InvalidId;
            const tab_gop = try seen_tabs.getOrPut(gpa, tid);
            if (tab_gop.found_existing) return error.DuplicateId;

            if (self.active_tab) |act| {
                if (act == tab.id) active_tab_found = true;
            }

            try validateTree(tab.root, gpa, self.next_pane_id, &seen_panes, 0);

            if (!tab.root.containsPane(tab.active_pane)) return error.InvalidActivePane;
            if (tab.zoomed_pane) |zp| {
                if (!tab.root.containsPane(zp)) return error.InvalidZoomedPane;
            }
        }

        if (self.tabs.items.len == 0) {
            if (self.active_tab != null) return error.InvalidActiveTab;
        } else {
            if (self.active_tab == null or !active_tab_found) return error.InvalidActiveTab;
        }
    }

    /// Serializes `self` into JSON metadata bytes for `Session.updateMetadata`.
    pub fn toMetadataBytes(self: *const SessionLayout, gpa: std.mem.Allocator) std.mem.Allocator.Error![]u8 {
        var arena_state: std.heap.ArenaAllocator = .init(gpa);
        defer arena_state.deinit();
        const arena = arena_state.allocator();

        const dto = try self.toDto(arena);
        return try std.json.Stringify.valueAlloc(gpa, dto, .{});
    }

    /// Parses JSON metadata bytes and enforces full structural `validate()` before returning.
    pub fn fromMetadataBytes(gpa: std.mem.Allocator, bytes: []const u8) LayoutError!SessionLayout {
        if (bytes.len > MAX_LAYOUT_JSON_BYTES) return error.PayloadTooLarge;

        var parsed = std.json.parseFromSlice(LayoutDto, gpa, bytes, .{
            .ignore_unknown_fields = true,
        }) catch |err| switch (err) {
            error.OutOfMemory => return error.OutOfMemory,
            else => return error.InvalidJson,
        };
        defer parsed.deinit();

        var layout = try fromDto(gpa, parsed.value);
        errdefer layout.deinit(gpa);
        try layout.validate(gpa);
        return layout;
    }

    fn findTabIndex(self: *const SessionLayout, tab_id: TabId) ?usize {
        for (self.tabs.items, 0..) |tab, i| {
            if (tab.id == tab_id) return i;
        }
        return null;
    }

    fn findTabContainingPane(self: *const SessionLayout, pane_id: PaneId) ?usize {
        for (self.tabs.items, 0..) |tab, i| {
            if (tab.root.containsPane(pane_id)) return i;
        }
        return null;
    }

    fn findPaneByProc(self: *const SessionLayout, proc_id: core.ProcId) ?PaneId {
        for (self.tabs.items) |tab| {
            if (tab.root.findProcPane(proc_id)) |pid| return pid;
        }
        return null;
    }

    fn toDto(self: *const SessionLayout, arena: std.mem.Allocator) std.mem.Allocator.Error!LayoutDto {
        const sid_hex = try arena.dupe(u8, &self.session_id.toHex());
        const tab_dtos = try arena.alloc(TabDto, self.tabs.items.len);
        for (self.tabs.items, 0..) |tab, i| {
            tab_dtos[i] = .{
                .id = tab.id.raw(),
                .title = tab.title,
                .root = try nodeToDto(tab.root, arena),
                .active_pane = tab.active_pane.raw(),
                .zoomed_pane = if (tab.zoomed_pane) |z| z.raw() else null,
            };
        }
        return .{
            .schema_version = self.schema_version,
            .session_id = sid_hex,
            .tabs = tab_dtos,
            .active_tab = if (self.active_tab) |t| t.raw() else null,
            .next_tab_id = self.next_tab_id,
            .next_pane_id = self.next_pane_id,
        };
    }
};

fn validateTree(
    node: *const SplitNode,
    gpa: std.mem.Allocator,
    next_pane_id: u64,
    seen_panes: *std.AutoHashMapUnmanaged(u64, void),
    depth: usize,
) LayoutError!void {
    if (depth > MAX_SPLIT_DEPTH) return error.DepthExceeded;
    switch (node.*) {
        .pane => |p| {
            const pid = p.pane_id.raw();
            if (pid == 0 or pid >= next_pane_id) return error.InvalidId;
            const gop = try seen_panes.getOrPut(gpa, pid);
            if (gop.found_existing) return error.DuplicateId;
        },
        .split => |s| {
            if (s.ratio_permille < MIN_RATIO_PERMILLE or s.ratio_permille > MAX_RATIO_PERMILLE) {
                return error.InvalidRatio;
            }
            try validateTree(s.first, gpa, next_pane_id, seen_panes, depth + 1);
            try validateTree(s.second, gpa, next_pane_id, seen_panes, depth + 1);
        },
    }
}

// -----------------------------------------------------------------------------
// JSON Persistence DTOs
// -----------------------------------------------------------------------------

const NodeKindDto = enum { pane, split };

const SplitNodeDto = struct {
    kind: NodeKindDto,
    pane_id: ?u64 = null,
    proc_id: ?[]const u8 = null,
    axis: ?[]const u8 = null,
    ratio_permille: ?u16 = null,
    first: ?*const SplitNodeDto = null,
    second: ?*const SplitNodeDto = null,
};

const TabDto = struct {
    id: u64,
    title: []const u8,
    root: SplitNodeDto,
    active_pane: u64,
    zoomed_pane: ?u64 = null,
};

const LayoutDto = struct {
    schema_version: u32,
    session_id: []const u8,
    tabs: []const TabDto,
    active_tab: ?u64 = null,
    next_tab_id: u64,
    next_pane_id: u64,
};

fn nodeToDto(node: *const SplitNode, arena: std.mem.Allocator) std.mem.Allocator.Error!SplitNodeDto {
    switch (node.*) {
        .pane => |p| return .{
            .kind = .pane,
            .pane_id = p.pane_id.raw(),
            .proc_id = try arena.dupe(u8, &p.proc_id.toHex()),
        },
        .split => |s| {
            const first_dto = try arena.create(SplitNodeDto);
            first_dto.* = try nodeToDto(s.first, arena);
            const second_dto = try arena.create(SplitNodeDto);
            second_dto.* = try nodeToDto(s.second, arena);
            return .{
                .kind = .split,
                .axis = s.axis.asStr(),
                .ratio_permille = s.ratio_permille,
                .first = first_dto,
                .second = second_dto,
            };
        },
    }
}

fn fromDto(gpa: std.mem.Allocator, dto: LayoutDto) LayoutError!SessionLayout {
    if (dto.schema_version != SCHEMA_VERSION) return error.InvalidSchemaVersion;
    const session_id = core.SessionId.fromHex(dto.session_id) catch return error.InvalidJson;

    var layout: SessionLayout = .{
        .schema_version = dto.schema_version,
        .session_id = session_id,
        .tabs = .empty,
        .active_tab = if (dto.active_tab) |t| TabId.init(t) else null,
        .next_tab_id = dto.next_tab_id,
        .next_pane_id = dto.next_pane_id,
    };
    errdefer layout.deinit(gpa);

    try layout.tabs.ensureTotalCapacity(gpa, dto.tabs.len);
    for (dto.tabs) |t_dto| {
        const title_copy = try gpa.dupe(u8, t_dto.title);
        errdefer gpa.free(title_copy);
        const root = try nodeFromDto(gpa, &t_dto.root, 0);
        errdefer root.destroy(gpa);

        layout.tabs.appendAssumeCapacity(.{
            .id = TabId.init(t_dto.id),
            .title = title_copy,
            .root = root,
            .active_pane = PaneId.init(t_dto.active_pane),
            .zoomed_pane = if (t_dto.zoomed_pane) |z| PaneId.init(z) else null,
        });
    }
    return layout;
}

fn nodeFromDto(gpa: std.mem.Allocator, dto: *const SplitNodeDto, depth: usize) LayoutError!*SplitNode {
    if (depth > MAX_SPLIT_DEPTH) return error.DepthExceeded;
    switch (dto.kind) {
        .pane => {
            const pid_raw = dto.pane_id orelse return error.InvalidJson;
            const proc_hex = dto.proc_id orelse return error.InvalidJson;
            const proc_id = core.ProcId.fromHex(proc_hex) catch return error.InvalidJson;
            const node = try gpa.create(SplitNode);
            node.* = .{ .pane = .{ .pane_id = PaneId.init(pid_raw), .proc_id = proc_id } };
            return node;
        },
        .split => {
            const axis_str = dto.axis orelse return error.InvalidJson;
            const axis = SplitAxis.fromStr(axis_str) orelse return error.InvalidJson;
            const ratio = dto.ratio_permille orelse DEFAULT_RATIO_PERMILLE;
            const first_dto = dto.first orelse return error.InvalidJson;
            const second_dto = dto.second orelse return error.InvalidJson;

            const first = try nodeFromDto(gpa, first_dto, depth + 1);
            errdefer first.destroy(gpa);
            const second = try nodeFromDto(gpa, second_dto, depth + 1);
            errdefer second.destroy(gpa);

            const node = try gpa.create(SplitNode);
            node.* = .{
                .split = .{
                    .axis = axis,
                    .ratio_permille = ratio,
                    .first = first,
                    .second = second,
                },
            };
            return node;
        },
    }
}

// -----------------------------------------------------------------------------
// Unit & Fuzz Tests
// -----------------------------------------------------------------------------

test "SessionLayout tab/split/close/zoom/reorder/removeProc and mobile flattenPanes invariants" {
    const gpa = std.testing.allocator;
    const sess_id = core.SessionId.fromBytes(@splat(0x11));
    const p1 = core.ProcId.fromBytes(@splat(0x01));
    const p2 = core.ProcId.fromBytes(@splat(0x02));
    const p3 = core.ProcId.fromBytes(@splat(0x03));

    var layout = SessionLayout.init(sess_id);
    defer layout.deinit(gpa);

    const t1 = try layout.openTab(gpa, "main", p1);
    const t2 = try layout.openTab(gpa, "logs", p3);
    try layout.renameTab(gpa, t1.tab_id, "editor");
    try layout.reorderTab(t2.tab_id, 0);
    try std.testing.expectEqual(t2.tab_id, layout.tabs.items[0].id);
    try layout.focusTab(t1.tab_id);

    const pane2 = try layout.splitPane(gpa, t1.pane_id, .horizontal, 600, p2);
    const pane3 = try layout.splitPane(gpa, pane2, .vertical, 400, p3);
    try layout.resizeSplit(pane3, 550);
    try std.testing.expectError(error.InvalidRatio, layout.resizeSplit(pane3, 99));
    try std.testing.expectError(error.InvalidRatio, layout.resizeSplit(pane3, 901));

    try std.testing.expect(try layout.toggleZoom(pane2));
    try std.testing.expect(!try layout.toggleZoom(pane2));

    // Mobile flat projection preserves left-to-right / top-to-bottom order
    const flat = try layout.tabs.items[1].flattenPanes(gpa);
    defer gpa.free(flat);
    try std.testing.expectEqual(@as(usize, 3), flat.len);
    try std.testing.expectEqual(t1.pane_id, flat[0].pane_id);
    try std.testing.expectEqual(pane2, flat[1].pane_id);
    try std.testing.expectEqual(pane3, flat[2].pane_id);

    try layout.validate(gpa);

    // removeProc removes p3 from BOTH tabs; t2 only had p3 so t2 closes automatically!
    const removed_cnt = layout.removeProc(gpa, p3);
    try std.testing.expectEqual(@as(usize, 2), removed_cnt);
    try std.testing.expectEqual(@as(usize, 1), layout.tabs.items.len);
    try layout.validate(gpa);

    // JSON roundtrip
    const json = try layout.toMetadataBytes(gpa);
    defer gpa.free(json);
    var decoded = try SessionLayout.fromMetadataBytes(gpa, json);
    defer decoded.deinit(gpa);
    try decoded.validate(gpa);
    try std.testing.expectEqual(@as(usize, 1), decoded.tabs.items.len);
    try std.testing.expectEqualStrings("editor", decoded.tabs.items[0].title);
}

test "SessionLayout rejects malicious maxInt(u64) next_id, invalid ratios, and duplicate IDs" {
    const gpa = std.testing.allocator;
    const sid_hex = core.SessionId.fromBytes(@splat(0xaa)).toHex();
    const pid_hex = core.ProcId.fromBytes(@splat(0xbb)).toHex();

    const max_u64_json = try std.fmt.allocPrint(
        gpa,
        "{{\"schema_version\":1,\"session_id\":\"{s}\",\"tabs\":[{{\"id\":1,\"title\":\"x\",\"root\":{{\"kind\":\"pane\",\"pane_id\":1,\"proc_id\":\"{s}\"}},\"active_pane\":1}}],\"active_tab\":1,\"next_tab_id\":18446744073709551615,\"next_pane_id\":2}}",
        .{ sid_hex, pid_hex },
    );
    defer gpa.free(max_u64_json);
    try std.testing.expectError(error.IdOverflow, SessionLayout.fromMetadataBytes(gpa, max_u64_json));

    const bad_ratio_json = try std.fmt.allocPrint(
        gpa,
        "{{\"schema_version\":1,\"session_id\":\"{s}\",\"tabs\":[{{\"id\":1,\"title\":\"x\",\"root\":{{\"kind\":\"split\",\"axis\":\"horizontal\",\"ratio_permille\":50,\"first\":{{\"kind\":\"pane\",\"pane_id\":1,\"proc_id\":\"{s}\"}},\"second\":{{\"kind\":\"pane\",\"pane_id\":2,\"proc_id\":\"{s}\"}}}},\"active_pane\":1}}],\"active_tab\":1,\"next_tab_id\":2,\"next_pane_id\":3}}",
        .{ sid_hex, pid_hex, pid_hex },
    );
    defer gpa.free(bad_ratio_json);
    try std.testing.expectError(error.InvalidRatio, SessionLayout.fromMetadataBytes(gpa, bad_ratio_json));

    const dup_pane_json = try std.fmt.allocPrint(
        gpa,
        "{{\"schema_version\":1,\"session_id\":\"{s}\",\"tabs\":[{{\"id\":1,\"title\":\"x\",\"root\":{{\"kind\":\"split\",\"axis\":\"horizontal\",\"ratio_permille\":500,\"first\":{{\"kind\":\"pane\",\"pane_id\":1,\"proc_id\":\"{s}\"}},\"second\":{{\"kind\":\"pane\",\"pane_id\":1,\"proc_id\":\"{s}\"}}}},\"active_pane\":1}}],\"active_tab\":1,\"next_tab_id\":2,\"next_pane_id\":3}}",
        .{ sid_hex, pid_hex, pid_hex },
    );
    defer gpa.free(dup_pane_json);
    try std.testing.expectError(error.DuplicateId, SessionLayout.fromMetadataBytes(gpa, dup_pane_json));
}

test "fuzz SessionLayout.fromMetadataBytes never panics, overflows, or leaks" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            if (SessionLayout.fromMetadataBytes(gpa, buf[0..n])) |layout_const| {
                var layout = layout_const;
                defer layout.deinit(gpa);
                try layout.validate(gpa);
            } else |_| {}
        }
    }.testOne, .{});
}

test {
    std.testing.refAllDecls(@This());
}
