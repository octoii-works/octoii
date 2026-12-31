//! Opaque continuation fields are owned by history. They are visible only
//! in requests to the original model and a matching nonempty source.
const std = @import("std");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const tools = @import("../tools.zig");
const Entry = @import("../storage.zig").Entry;
const Change = @import("commit.zig").Change;
const A = std.mem.Allocator;
const Text = []const u8;

fn data(block: msg.AssistantContent) ?std.json.Value {
    return switch (block) {
        .text => null,
        .reasoning => |r| r.provider_data,
        .tool_call => |c| c.provider_data,
    };
}

fn private(m: msg.Message) bool {
    if (m != .assistant) return false;
    if (m.assistant.source != null) return true;
    for (m.assistant.content) |block| if (data(block) != null) return true;
    return false;
}

/// The stream assembler has already checked the position, kind and payload
/// of every snapshot block. Never import a provider's call ID as a kernel ID.
pub fn retain(a: A, verified: []msg.AssistantContent, snapshot: ?[]const msg.AssistantContent, source: ?Text) !?Text {
    const origin = source orelse return null;
    const blocks = snapshot orelse return null;
    var remaining: usize = 1024 * 1024;
    var found = false;
    for (blocks, verified) |block, *dest| {
        const value = data(block) orelse continue;
        const n = try tools.jsonSize(value);
        if (n > remaining) return error.MessageTooLarge;
        remaining -= n;
        switch (dest.*) {
            .tool_call => |*call| call.provider_data = try tools.cloneJson(a, value),
            .reasoning => |*r| r.provider_data = try tools.cloneJson(a, value),
            .text => unreachable,
        }
        found = true;
    }
    return if (found) try a.dupe(u8, origin) else null;
}

pub fn publicMessage(a: A, m: msg.Message) !msg.Message {
    if (!private(m)) return m;
    var copy = m;
    copy.assistant.source = null;
    const blocks = try a.dupe(msg.AssistantContent, m.assistant.content);
    for (blocks) |*block| switch (block.*) {
        .reasoning => |*r| r.provider_data = null,
        .tool_call => |*c| c.provider_data = null,
        .text => {},
    };
    copy.assistant.content = blocks;
    return copy;
}

pub fn publicEntries(a: A, rows: []const Entry) ![]const Entry {
    var copy: ?[]Entry = null;
    for (rows, 0..) |row, i| {
        if (row.data != .message or !private(row.data.message)) continue;
        if (copy == null) copy = try a.dupe(Entry, rows);
        copy.?[i].data.message = try publicMessage(a, row.data.message);
    }
    return copy orelse rows;
}

fn redact(m: msg.Message, ref: model.ModelRef, source: ?Text) bool {
    if (!private(m)) return false;
    const actual = m.assistant.source orelse return true;
    return !std.mem.eql(u8, actual, source orelse return true) or
        !std.mem.eql(u8, ref.provider, m.assistant.model.provider) or
        !std.mem.eql(u8, ref.id, m.assistant.model.id);
}

pub fn prepare(th: anytype, change: *Change) !void {
    if (change.next == null or change.retry_at != null) return;
    const ref = if (change.resuming) th.phase.active.model else th.settings.model;
    const source = if (change.resuming) th.phase.active.source else th.settings.source;
    const a = th.runtime.request_arena.allocator();
    // An existing preview or a replacement window already includes the
    // pending suffix. Allocate a separate view only for a foreign binding.
    const prior: []const msg.Message = if (change.window == null and change.request_items == null) th.store.context.items else &.{};
    const suffix = change.request_items orelse change.items;
    var copy: ?[]msg.Message = null;
    for ([_][]const msg.Message{ prior, suffix }, [_]usize{ 0, prior.len }) |items, offset| {
        for (items, 0..) |item, i| {
            if (!redact(item, ref, source)) continue;
            if (copy == null) copy = try std.mem.concat(a, msg.Message, &.{ prior, suffix });
            copy.?[offset + i] = try publicMessage(a, item);
        }
    }
    if (copy) |items| change.request_items = items;
}
