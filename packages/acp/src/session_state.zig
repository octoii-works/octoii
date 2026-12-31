//! Deterministic ACP v2 session state projector.
//! Pure portable Zig: aggregates streaming chunks and applies ACP v2 patch
//! semantics (`omit` keeps prior value, `null` clears, non-null replaces).
const std = @import("std");
const protocol = @import("protocol.zig");
const Allocator = std.mem.Allocator;
const Text = []const u8;
const eql = std.mem.eql;

pub const ForegroundState = enum {
    unknown,
    idle,
    running,
    requires_action,
};

pub const MessageRole = enum {
    user,
    agent,
    thought,
};

pub const OwnedBlock = union(enum) {
    text: []u8,
    image: struct {
        data: []u8,
        mime_type: []u8,
        uri: ?[]u8 = null,
    },
    resource_link: struct {
        name: []u8,
        uri: []u8,
        title: ?[]u8 = null,
        description: ?[]u8 = null,
        mime_type: ?[]u8 = null,
    },

    pub fn cloneFrom(gpa: Allocator, blk: protocol.ContentBlock) !?OwnedBlock {
        return switch (blk) {
            .text => |t| .{ .text = try gpa.dupe(u8, t) },
            .image => |img| blk_img: {
                const data = try gpa.dupe(u8, img.data);
                errdefer gpa.free(data);
                const mime = try gpa.dupe(u8, img.mime_type);
                errdefer gpa.free(mime);
                const uri = if (img.uri) |u| try gpa.dupe(u8, u) else null;
                break :blk_img .{ .image = .{ .data = data, .mime_type = mime, .uri = uri } };
            },
            .resource_link => |rl| blk_rl: {
                const name = try gpa.dupe(u8, rl.name);
                errdefer gpa.free(name);
                const uri = try gpa.dupe(u8, rl.uri);
                errdefer gpa.free(uri);
                const title = if (rl.title) |t| try gpa.dupe(u8, t) else null;
                errdefer if (title) |t| gpa.free(t);
                const desc = if (rl.description) |d| try gpa.dupe(u8, d) else null;
                errdefer if (desc) |d| gpa.free(d);
                const mime = if (rl.mime_type) |m| try gpa.dupe(u8, m) else null;
                break :blk_rl .{ .resource_link = .{
                    .name = name,
                    .uri = uri,
                    .title = title,
                    .description = desc,
                    .mime_type = mime,
                } };
            },
            .unknown => null,
        };
    }

    pub fn deinit(self: *OwnedBlock, gpa: Allocator) void {
        switch (self.*) {
            .text => |t| gpa.free(t),
            .image => |img| {
                gpa.free(img.data);
                gpa.free(img.mime_type);
                if (img.uri) |u| gpa.free(u);
            },
            .resource_link => |rl| {
                gpa.free(rl.name);
                gpa.free(rl.uri);
                if (rl.title) |t| gpa.free(t);
                if (rl.description) |d| gpa.free(d);
                if (rl.mime_type) |m| gpa.free(m);
            },
        }
    }
};

pub const ProjectedMessage = struct {
    role: MessageRole,
    id: []u8,
    blocks: std.ArrayList(OwnedBlock) = .empty,

    pub fn deinit(self: *ProjectedMessage, gpa: Allocator) void {
        gpa.free(self.id);
        for (self.blocks.items) |*b| b.deinit(gpa);
        self.blocks.deinit(gpa);
    }

    pub fn text(self: *const ProjectedMessage) Text {
        for (self.blocks.items) |b| if (b == .text) return b.text;
        return "";
    }
};

pub const ProjectedToolCall = struct {
    id: []u8,
    name: ?[]u8 = null,
    title: ?[]u8 = null,
    kind: ?protocol.ToolKind = null,
    status: ?protocol.ToolCallStatus = null,
    content: std.ArrayList(OwnedBlock) = .empty,
    cancellable: bool = false,

    pub fn deinit(self: *ProjectedToolCall, gpa: Allocator) void {
        gpa.free(self.id);
        if (self.name) |n| gpa.free(n);
        if (self.title) |t| gpa.free(t);
        for (self.content.items) |*b| b.deinit(gpa);
        self.content.deinit(gpa);
    }
};

pub const ProjectedCompaction = struct {
    id: []u8,
    status: ?protocol.CompactionStatus = null,
    summary: std.ArrayList(OwnedBlock) = .empty,
    err: ?[]u8 = null,

    pub fn deinit(self: *ProjectedCompaction, gpa: Allocator) void {
        gpa.free(self.id);
        for (self.summary.items) |*b| b.deinit(gpa);
        self.summary.deinit(gpa);
        if (self.err) |e| gpa.free(e);
    }
};

pub const OwnedConfigOption = struct {
    kind: protocol.SessionConfigOption.Kind = .select,
    config_id: []u8,
    name: []u8,
    category: ?[]u8 = null,
    current_value: []u8,
    current_bool: bool = false,
    other_type: ?[]u8 = null,
    raw_json: ?[]u8 = null,
    options: []OwnedSelectOption,

    pub const OwnedSelectOption = struct {
        value: []u8,
        name: []u8,
        description: ?[]u8 = null,
    };

    pub fn cloneFrom(gpa: Allocator, opt: protocol.SessionConfigOption) !OwnedConfigOption {
        const cid = try gpa.dupe(u8, opt.config_id);
        errdefer gpa.free(cid);
        const name = try gpa.dupe(u8, opt.name);
        errdefer gpa.free(name);
        const cat = if (opt.category) |c| try gpa.dupe(u8, c) else null;
        errdefer if (cat) |c| gpa.free(c);
        const cur = try gpa.dupe(u8, opt.current_value);
        errdefer gpa.free(cur);
        const other = if (opt.other_type) |ot| try gpa.dupe(u8, ot) else null;
        errdefer if (other) |ot| gpa.free(ot);
        const raw_json = if (opt.raw_object) |raw| try std.json.Stringify.valueAlloc(gpa, raw, .{}) else null;
        errdefer if (raw_json) |rj| gpa.free(rj);
        const items = try gpa.alloc(OwnedSelectOption, opt.options.len);
        var built: usize = 0;
        errdefer {
            for (items[0..built]) |it| {
                gpa.free(it.value);
                gpa.free(it.name);
                if (it.description) |d| gpa.free(d);
            }
            gpa.free(items);
        }
        for (opt.options, 0..) |src, i| {
            const v = try gpa.dupe(u8, src.value);
            errdefer gpa.free(v);
            const n = try gpa.dupe(u8, src.name);
            errdefer gpa.free(n);
            const d = if (src.description) |desc| try gpa.dupe(u8, desc) else null;
            items[i] = .{ .value = v, .name = n, .description = d };
            built += 1;
        }
        return .{
            .kind = opt.kind,
            .config_id = cid,
            .name = name,
            .category = cat,
            .current_value = cur,
            .current_bool = opt.current_bool,
            .other_type = other,
            .raw_json = raw_json,
            .options = items,
        };
    }

    pub fn deinit(self: *OwnedConfigOption, gpa: Allocator) void {
        gpa.free(self.config_id);
        gpa.free(self.name);
        if (self.category) |c| gpa.free(c);
        gpa.free(self.current_value);
        if (self.other_type) |ot| gpa.free(ot);
        if (self.raw_json) |rj| gpa.free(rj);
        for (self.options) |it| {
            gpa.free(it.value);
            gpa.free(it.name);
            if (it.description) |d| gpa.free(d);
        }
        gpa.free(self.options);
    }
};

pub const SessionState = struct {
    gpa: Allocator,
    foreground: ForegroundState = .unknown,
    stop_reason: ?protocol.StopReason = null,
    last_error_code: ?i32 = null,
    last_error_message: ?[]u8 = null,
    title: ?[]u8 = null,
    updated_at: ?[]u8 = null,
    messages: std.ArrayList(ProjectedMessage) = .empty,
    tool_calls: std.ArrayList(ProjectedToolCall) = .empty,
    compactions: std.ArrayList(ProjectedCompaction) = .empty,
    config_options: std.ArrayList(OwnedConfigOption) = .empty,
    used_tokens: ?u64 = null,
    context_size: ?u64 = null,
    cost_amount: ?f64 = null,
    replays_completed: u32 = 0,

    pub fn init(gpa: Allocator) SessionState {
        return .{ .gpa = gpa };
    }

    pub fn deinit(self: *SessionState) void {
        if (self.last_error_message) |m| self.gpa.free(m);
        if (self.title) |t| self.gpa.free(t);
        if (self.updated_at) |u| self.gpa.free(u);
        for (self.messages.items) |*m| m.deinit(self.gpa);
        self.messages.deinit(self.gpa);
        for (self.tool_calls.items) |*tc| tc.deinit(self.gpa);
        self.tool_calls.deinit(self.gpa);
        for (self.compactions.items) |*c| c.deinit(self.gpa);
        self.compactions.deinit(self.gpa);
        self.clearConfigOptions();
        self.config_options.deinit(self.gpa);
    }

    pub fn apply(self: *SessionState, update: protocol.SessionUpdate) !void {
        switch (update) {
            .user_message_chunk => |c| try self.appendChunk(.user, c.message_id, c.content),
            .user_message => |m| try self.upsertMessage(.user, m.message_id, m.content),
            .agent_message_chunk => |c| try self.appendChunk(.agent, c.message_id, c.content),
            .agent_message => |m| try self.upsertMessage(.agent, m.message_id, m.content),
            .agent_thought_chunk => |c| try self.appendChunk(.thought, c.message_id, c.content),
            .agent_thought => |m| try self.upsertMessage(.thought, m.message_id, m.content),
            .state_update => |st| try self.applyState(st),
            .tool_call_update => |tc| try self.applyToolCall(tc),
            .tool_call_content_chunk => |cc| try self.appendToolContent(cc.tool_call_id, cc.content),
            .compaction_update => |cu| try self.applyCompaction(cu),
            .usage_update => |uu| {
                if (uu.used) |u| self.used_tokens = u;
                if (uu.size) |s| self.context_size = s;
                if (uu.cost) |c| self.cost_amount = c.amount;
            },
            .config_option_update => |opts| try self.replaceConfigOptions(opts),
            .session_info_update => |info| {
                try applyPatchStr(self.gpa, &self.title, info.title);
                try applyPatchStr(self.gpa, &self.updated_at, info.updated_at);
            },
            .replay_complete => self.replays_completed += 1,
            .unknown => {},
        }
    }

    pub fn replaceConfigOptions(self: *SessionState, opts: []const protocol.SessionConfigOption) !void {
        var next: std.ArrayList(OwnedConfigOption) = .empty;
        errdefer {
            for (next.items) |*o| o.deinit(self.gpa);
            next.deinit(self.gpa);
        }
        for (opts) |o| {
            var cloned = try OwnedConfigOption.cloneFrom(self.gpa, o);
            errdefer cloned.deinit(self.gpa);
            try next.append(self.gpa, cloned);
        }
        self.clearConfigOptions();
        self.config_options.deinit(self.gpa);
        self.config_options = next;
    }

    pub fn findToolCall(self: *const SessionState, id: Text) ?*const ProjectedToolCall {
        for (self.tool_calls.items) |*tc| if (eql(u8, tc.id, id)) return tc;
        return null;
    }

    pub fn findMessage(self: *const SessionState, role: MessageRole, id: Text) ?*const ProjectedMessage {
        for (self.messages.items) |*m| if (m.role == role and eql(u8, m.id, id)) return m;
        return null;
    }

    fn clearConfigOptions(self: *SessionState) void {
        for (self.config_options.items) |*o| o.deinit(self.gpa);
        self.config_options.clearRetainingCapacity();
    }

    fn applyState(self: *SessionState, st: protocol.StateUpdate) !void {
        if (self.last_error_message) |m| {
            self.gpa.free(m);
            self.last_error_message = null;
        }
        self.last_error_code = null;
        switch (st) {
            .running => {
                self.foreground = .running;
                self.stop_reason = null;
            },
            .requires_action => {
                self.foreground = .requires_action;
                self.stop_reason = null;
            },
            .unknown => {
                self.foreground = .unknown;
                self.stop_reason = null;
            },
            .idle => |idle| {
                self.foreground = .idle;
                self.stop_reason = idle.stop_reason;
                if (idle.err) |e| {
                    self.last_error_code = e.code;
                    self.last_error_message = try self.gpa.dupe(u8, e.message);
                }
            },
        }
    }

    fn findOrCreateMessage(self: *SessionState, role: MessageRole, id: Text) !*ProjectedMessage {
        for (self.messages.items) |*m| {
            if (m.role == role and eql(u8, m.id, id)) return m;
        }
        const owned_id = try self.gpa.dupe(u8, id);
        errdefer self.gpa.free(owned_id);
        try self.messages.append(self.gpa, .{ .role = role, .id = owned_id });
        return &self.messages.items[self.messages.items.len - 1];
    }

    fn appendChunk(self: *SessionState, role: MessageRole, id: Text, blk: protocol.ContentBlock) !void {
        const target = try self.findOrCreateMessage(role, id);
        if (blk == .text and target.blocks.items.len > 0) {
            const last = &target.blocks.items[target.blocks.items.len - 1];
            if (last.* == .text) {
                const merged = try std.mem.concat(self.gpa, u8, &.{ last.text, blk.text });
                self.gpa.free(last.text);
                last.text = merged;
                return;
            }
        }
        if (try OwnedBlock.cloneFrom(self.gpa, blk)) |owned| {
            var copy = owned;
            errdefer copy.deinit(self.gpa);
            try target.blocks.append(self.gpa, copy);
        }
    }

    fn upsertMessage(self: *SessionState, role: MessageRole, id: Text, content: ?[]const protocol.ContentBlock) !void {
        const target = try self.findOrCreateMessage(role, id);
        const blocks = content orelse return;
        var next: std.ArrayList(OwnedBlock) = .empty;
        errdefer {
            for (next.items) |*b| b.deinit(self.gpa);
            next.deinit(self.gpa);
        }
        for (blocks) |blk| {
            if (try OwnedBlock.cloneFrom(self.gpa, blk)) |owned| {
                var copy = owned;
                errdefer copy.deinit(self.gpa);
                try next.append(self.gpa, copy);
            }
        }
        for (target.blocks.items) |*b| b.deinit(self.gpa);
        target.blocks.deinit(self.gpa);
        target.blocks = next;
    }

    fn findOrCreateToolCall(self: *SessionState, id: Text) !*ProjectedToolCall {
        for (self.tool_calls.items) |*tc| {
            if (eql(u8, tc.id, id)) return tc;
        }
        const owned_id = try self.gpa.dupe(u8, id);
        errdefer self.gpa.free(owned_id);
        try self.tool_calls.append(self.gpa, .{ .id = owned_id });
        return &self.tool_calls.items[self.tool_calls.items.len - 1];
    }

    fn applyToolCall(self: *SessionState, patch: protocol.ToolCallUpdate) !void {
        const tc = try self.findOrCreateToolCall(patch.tool_call_id);
        try applyPatchStr(self.gpa, &tc.name, patch.name);
        try applyPatchStr(self.gpa, &tc.title, patch.title);
        switch (patch.kind) {
            .omit => {},
            .clear => tc.kind = null,
            .set => |k| tc.kind = k,
        }
        switch (patch.status) {
            .omit => {},
            .clear => tc.status = null,
            .set => |st| tc.status = st,
        }
        switch (patch.content) {
            .omit => {},
            .clear => {
                for (tc.content.items) |*b| b.deinit(self.gpa);
                tc.content.clearRetainingCapacity();
            },
            .set => |items| {
                var next: std.ArrayList(OwnedBlock) = .empty;
                errdefer {
                    for (next.items) |*b| b.deinit(self.gpa);
                    next.deinit(self.gpa);
                }
                for (items) |it| {
                    if (it == .content) {
                        if (try OwnedBlock.cloneFrom(self.gpa, it.content)) |owned| {
                            var copy = owned;
                            errdefer copy.deinit(self.gpa);
                            try next.append(self.gpa, copy);
                        }
                    }
                }
                for (tc.content.items) |*b| b.deinit(self.gpa);
                tc.content.deinit(self.gpa);
                tc.content = next;
            },
        }
        switch (patch.capabilities) {
            .omit => {},
            .clear => tc.cancellable = false,
            .set => |cap| tc.cancellable = cap.cancel,
        }
    }

    fn appendToolContent(self: *SessionState, id: Text, item: protocol.ToolCallContent) !void {
        const tc = try self.findOrCreateToolCall(id);
        if (item == .content) {
            if (try OwnedBlock.cloneFrom(self.gpa, item.content)) |owned| {
                var copy = owned;
                errdefer copy.deinit(self.gpa);
                try tc.content.append(self.gpa, copy);
            }
        }
    }

    fn applyCompaction(self: *SessionState, patch: protocol.CompactionUpdate) !void {
        const target = blk: {
            for (self.compactions.items) |*c| {
                if (eql(u8, c.id, patch.compaction_id)) break :blk c;
            }
            const owned_id = try self.gpa.dupe(u8, patch.compaction_id);
            errdefer self.gpa.free(owned_id);
            try self.compactions.append(self.gpa, .{ .id = owned_id });
            break :blk &self.compactions.items[self.compactions.items.len - 1];
        };
        switch (patch.status) {
            .omit => {},
            .clear => target.status = null,
            .set => |st| target.status = st,
        }
        switch (patch.summary) {
            .omit => {},
            .clear => {
                for (target.summary.items) |*b| b.deinit(self.gpa);
                target.summary.clearRetainingCapacity();
            },
            .set => |blocks| {
                var next: std.ArrayList(OwnedBlock) = .empty;
                errdefer {
                    for (next.items) |*b| b.deinit(self.gpa);
                    next.deinit(self.gpa);
                }
                for (blocks) |b| {
                    if (try OwnedBlock.cloneFrom(self.gpa, b)) |owned| {
                        var copy = owned;
                        errdefer copy.deinit(self.gpa);
                        try next.append(self.gpa, copy);
                    }
                }
                for (target.summary.items) |*b| b.deinit(self.gpa);
                target.summary.deinit(self.gpa);
                target.summary = next;
            },
        }
        try applyPatchStr(self.gpa, &target.err, patch.err);
    }
};

fn applyPatchStr(gpa: Allocator, dest: *?[]u8, patch: protocol.Patch(Text)) !void {
    switch (patch) {
        .omit => {},
        .clear => {
            if (dest.*) |old| gpa.free(old);
            dest.* = null;
        },
        .set => |val| {
            const copy = try gpa.dupe(u8, val);
            if (dest.*) |old| gpa.free(old);
            dest.* = copy;
        },
    }
}

test "SessionState projects chunks, upserts, and tri-state patch semantics cleanly" {
    const t = std.testing;
    var state = SessionState.init(t.allocator);
    defer state.deinit();

    try state.apply(.{ .state_update = .running });
    try t.expectEqual(ForegroundState.running, state.foreground);

    try state.apply(.{ .agent_message_chunk = .{ .message_id = "m1", .content = .{ .text = "Hel" } } });
    try state.apply(.{ .agent_message_chunk = .{ .message_id = "m1", .content = .{ .text = "lo" } } });
    try t.expectEqualStrings("Hello", state.findMessage(.agent, "m1").?.text());

    // ToolCallUpdate patch semantics: set -> omit preserves -> clear removes.
    try state.apply(.{ .tool_call_update = .{
        .tool_call_id = "tc1",
        .name = .{ .set = "read" },
        .title = .{ .set = "Read README.md" },
        .kind = .{ .set = .read },
        .status = .{ .set = .in_progress },
        .capabilities = .{ .set = .{ .cancel = true } },
    } });
    try state.apply(.{ .tool_call_update = .{
        .tool_call_id = "tc1",
        .title = .clear,
        .status = .{ .set = .completed },
    } });
    const tc = state.findToolCall("tc1").?;
    try t.expectEqualStrings("read", tc.name.?);
    try t.expectEqual(@as(?[]u8, null), tc.title);
    try t.expectEqual(protocol.ToolKind.read, tc.kind.?);
    try t.expectEqual(protocol.ToolCallStatus.completed, tc.status.?);
    try t.expect(tc.cancellable);

    // Session info patch + usage + compaction + replay_complete + idle.
    try state.apply(.{ .session_info_update = .{ .title = .{ .set = "Demo" }, .updated_at = .{ .set = "2026-12-31T00:00:00.000Z" } } });
    try state.apply(.{ .session_info_update = .{ .title = .omit } });
    try t.expectEqualStrings("Demo", state.title.?);
    try state.apply(.{ .session_info_update = .{ .title = .clear } });
    try t.expectEqual(@as(?[]u8, null), state.title);

    try state.apply(.{ .usage_update = .{ .used = 1200, .size = 32768, .cost = .{ .amount = 0.01 } } });
    try t.expectEqual(@as(?u64, 1200), state.used_tokens);
    try t.expectEqual(@as(?u64, 32768), state.context_size);

    try state.apply(.{ .compaction_update = .{ .compaction_id = "c1", .status = .{ .set = .completed } } });
    try t.expectEqual(protocol.CompactionStatus.completed, state.compactions.items[0].status.?);

    try state.apply(.replay_complete);
    try t.expectEqual(@as(u32, 1), state.replays_completed);

    try state.apply(.{ .state_update = .{ .idle = .{ .stop_reason = .cancelled } } });
    try t.expectEqual(ForegroundState.idle, state.foreground);
    try t.expectEqual(protocol.StopReason.cancelled, state.stop_reason.?);
}

fn checkAllocationFailurePaths(a: Allocator) !void {
    var state = SessionState.init(a);
    defer state.deinit();
    try state.apply(.{ .agent_message_chunk = .{ .message_id = "1", .content = .{ .text = "payload" } } });
    try state.apply(.{ .agent_message = .{ .message_id = "1", .content = &.{.{ .text = "full" }} } });
    try state.apply(.{ .tool_call_update = .{
        .tool_call_id = "t1",
        .name = .{ .set = "read" },
        .content = .{ .set = &.{.{ .content = .{ .text = "out" } }} },
    } });
    try state.apply(.{ .tool_call_content_chunk = .{
        .tool_call_id = "t1",
        .content = .{ .content = .{ .text = "more" } },
    } });
    try state.apply(.{ .compaction_update = .{
        .compaction_id = "c1",
        .summary = .{ .set = &.{.{ .text = "sum" }} },
    } });
    var scratch = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer scratch.deinit();
    const slider_raw = try std.json.parseFromSliceLeaky(
        std.json.Value,
        scratch.allocator(),
        \\{"configId":"slider","name":"Threshold","type":"_slider","currentValue":42,"min":0,"max":100}
    ,
        .{},
    );
    try state.replaceConfigOptions(&.{
        .{
            .kind = .select,
            .config_id = "model",
            .name = "Model",
            .category = "model",
            .current_value = "a/b",
            .options = &.{.{ .value = "a/b", .name = "B" }},
        },
        .{
            .kind = .boolean,
            .config_id = "auto",
            .name = "Auto",
            .current_bool = true,
        },
        .{
            .kind = .other,
            .config_id = "slider",
            .name = "Threshold",
            .other_type = "_slider",
            .raw_object = slider_raw,
        },
    });
}

test "SessionState releases owned allocations cleanly on every OOM point" {
    try std.testing.checkAllAllocationFailures(std.testing.allocator, checkAllocationFailurePaths, .{});
}
