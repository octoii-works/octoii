//! Deep copies for transitions, event replay and checkpoint restoration.
//! The caller owns the supplied arena. Stored result buffers use the Thread GPA.
const std = @import("std");
const Thread = @import("thread.zig").Thread;
const ev = @import("events.zig");
const model_mod = @import("model.zig");
const Allocator = std.mem.Allocator;
const Action = ev.Action;
const Message = ev.Message;
const codemode = @import("codemode.zig");
const registry = @import("registry.zig");
const Result = ev.Result;
const InputId = ev.InputId;
const PublicEvent = ev.PublicEvent;
const PersistedEvent = ev.PersistedEvent;
const ShellLogRecord = ev.ShellLogRecord;

pub fn copyOutputPath(a: Allocator, path: []const u8) ![]const u8 {
    if (path.len == 0 or path.len > 4096 or std.mem.findScalar(u8, path, 0) != null or !std.unicode.utf8ValidateSlice(path))
        return error.InvalidPath;
    return a.dupe(u8, path);
}

pub fn copyAction(a: Allocator, act: Action) !Action {
    return switch (act) {
        .read => |r| .{ .read = .{ .path = try a.dupe(u8, r.path), .offset = r.offset, .limit = r.limit } },
        .write => |w| .{ .write = .{ .path = try a.dupe(u8, w.path), .condition = w.condition, .version = w.version, .content = try a.dupe(u8, w.content) } },
        .edit => |e| .{ .edit = .{ .path = try a.dupe(u8, e.path), .version = e.version, .old = try a.dupe(u8, e.old), .new = try a.dupe(u8, e.new) } },
        .grep => |g| .{ .grep = .{ .pattern = try a.dupe(u8, g.pattern), .path = try a.dupe(u8, g.path), .include = try a.dupe(u8, g.include), .literal = g.literal, .ignoreCase = g.ignoreCase, .hidden = g.hidden, .offset = g.offset, .limit = g.limit } },
        .glob => |g| .{ .glob = .{ .pattern = try a.dupe(u8, g.pattern), .path = try a.dupe(u8, g.path), .hidden = g.hidden, .offset = g.offset, .limit = g.limit } },
        .shell => |s| .{ .shell = .{ .command = try a.dupe(u8, s.command), .timeoutMs = s.timeoutMs } },
        .execute => |x| .{ .execute = .{ .code = try a.dupe(u8, x.code) } },
        .external => |e| .{ .external = .{ .name = try a.dupe(u8, e.name), .arguments = try a.dupe(u8, e.arguments), .version = e.version, .read_only = e.read_only, .parallel = e.parallel } },
        .invalid => |inv| .{ .invalid = .{ .name = try a.dupe(u8, inv.name), .arguments = try a.dupe(u8, inv.arguments), .reason = try a.dupe(u8, inv.reason) } },
    };
}

pub fn copyScriptInput(a: Allocator, input: codemode.Input) !codemode.Input {
    const names = try a.alloc([]const u8, input.names.len);
    for (input.names, names) |n, *dst| dst.* = try a.dupe(u8, n);
    const bindings = try a.alloc(registry.Binding, input.bindings.len);
    for (input.bindings, bindings) |b, *dst| dst.* = .{
        .name = try a.dupe(u8, b.name),
        .version = b.version,
        .description = try a.dupe(u8, b.description),
        .input_schema = try a.dupe(u8, b.input_schema),
        .output_schema = if (b.output_schema) |o| try a.dupe(u8, o) else null,
        .read_only = b.read_only,
        .parallel = b.parallel,
    };
    return .{
        .code = try a.dupe(u8, input.code),
        .now = input.now,
        .seed = input.seed,
        .names = names,
        .maxCalls = input.maxCalls,
        .bindings = bindings,
        .engine_version = try a.dupe(u8, input.engine_version),
    };
}

pub fn cloneResult(a: Allocator, r: Result) !Result {
    var out = r;
    out.text = try a.dupe(u8, r.text);
    if (r.output_path) |p| out.output_path = try a.dupe(u8, p);
    if (r.image) |img| out.image = .{ .format = img.format, .width = img.width, .height = img.height, .data = try a.dupe(u8, img.data) };
    return out;
}

pub fn cloneEvent(a: Allocator, event: PersistedEvent) !PersistedEvent {
    var out = event;
    switch (out.data) {
        .input_accepted => |*x| x.text = try a.dupe(u8, x.text),
        .request_prepared => |*x| {
            x.inputs = try a.dupe(InputId, x.inputs);
            x.model = try x.model.copy(a);
        },
        .model_attempt => {},
        .model_response => |*x| {
            x.text = try a.dupe(u8, x.text);
            const calls = try a.alloc(ev.CallRecord, x.calls.len);
            for (x.calls, calls) |c, *dst| dst.* = .{
                .id = c.id,
                .action = try copyAction(a, c.action),
                .origin = if (c.origin) |o| try o.copy(a) else null,
            };
            x.calls = calls;
            if (x.items.len > 0) {
                const items = try a.alloc(model_mod.Item, x.items.len);
                for (x.items, items) |it, *dst| {
                    dst.* = it;
                    if (it.id) |id| dst.id = try a.dupe(u8, id);
                    if (it.encrypted_content) |ec| dst.encrypted_content = try a.dupe(u8, ec);
                    const parts = try a.alloc(model_mod.Part, it.parts.len);
                    for (it.parts, parts) |p, *pdst| pdst.* = .{ .kind = p.kind, .text = try a.dupe(u8, p.text) };
                    dst.parts = parts;
                }
                x.items = items;
            }
        },
        .hook_requested => |*x| {
            x.action = try copyAction(a, x.action);
            if (x.actual) |r| x.actual = try cloneResult(a, r);
        },
        .hook_settled => |*x| {
            if (x.rewritten_action) |act| x.rewritten_action = try copyAction(a, act);
        },
        .tool_intent => |*x| x.action = try copyAction(a, x.action),
        .tool_finished => |*x| {
            x.result = try cloneResult(a, x.result);
            if (x.display_text) |t| x.display_text = try a.dupe(u8, t);
        },
        .script_checkpoint => |*x| {
            x.input = try copyScriptInput(a, x.input);
            const entries = try a.alloc(codemode.Entry, x.entries.len);
            for (x.entries, entries) |en, *dst| dst.* = .{
                .id = en.id,
                .name = try a.dupe(u8, en.name),
                .args = try a.dupe(u8, en.args),
                .settlement = try a.dupe(u8, en.settlement),
            };
            x.entries = entries;
            if (x.pending) |p| x.pending = .{
                .id = p.id,
                .name = try a.dupe(u8, p.name),
                .args = try a.dupe(u8, p.args),
                .action = try copyAction(a, p.action),
            };
            x.images = try a.dupe(ev.ImageRef, x.images);
            const slots = try a.alloc(ev.ScriptSlotRecord, x.slots.len);
            for (x.slots, slots) |s, *dst| dst.* = .{
                .ticket = s.ticket,
                .action = try copyAction(a, s.action),
                .stage = s.stage,
                .result = if (s.result) |r| try cloneResult(a, r) else null,
                .pending = if (s.pending) |p| .{
                    .id = p.id,
                    .name = try a.dupe(u8, p.name),
                    .args = try a.dupe(u8, p.args),
                    .action = try copyAction(a, p.action),
                } else null,
            };
            x.slots = slots;
        },
        .configured => |*x| {
            if (x.model) |m| x.model = try m.copy(a);
        },
        .compacted => |*x| {
            x.pins = try a.dupe(usize, x.pins);
            x.summary = try a.dupe(u8, x.summary);
        },
        .cancel_requested => {},
        .turn_finished => |*x| {
            x.text = try a.dupe(u8, x.text);
            x.unprocessed = try a.dupe(InputId, x.unprocessed);
        },
        .forked => |*x| {
            x.summary = try a.dupe(u8, x.summary);
            x.pins = try a.dupe(usize, x.pins);
            x.shell_logs = try a.dupe(ShellLogRecord, x.shell_logs);
        },
        .citation => {},
        .inherited => |*fm| {
            fm.message = switch (fm.message) {
                .user => |u| .{ .user = .{ .id = u.id, .text = try a.dupe(u8, u.text), .pipe_offset = u.pipe_offset } },
                .assistant => |t| .{ .assistant = try a.dupe(u8, t) },
                .call => |c| .{ .call = .{ .id = c.id, .action = try copyAction(a, c.action), .origin = if (c.origin) |o| try o.copy(a) else null } },
                .result => |r| .{ .result = .{ .id = r.id, .value = try cloneResult(a, r.value), .batch_end = r.batch_end } },
                .reply => |rep| .{ .reply = try model_mod.Reply.copy(a, rep.binding, try a.dupe(u8, rep.text), rep.items) },
            };
        },
        .output_expired => {},
    }
    return out;
}

pub fn clonePublicEvent(a: Allocator, pe: PublicEvent) !PublicEvent {
    return switch (pe) {
        .text_delta => |d| .{ .text_delta = .{ .turn = d.turn, .text = try a.dupe(u8, d.text) } },
        .reasoning_delta => |d| .{ .reasoning_delta = .{ .turn = d.turn, .text = try a.dupe(u8, d.text) } },
        .tool_progress => |p| .{ .tool_progress = .{ .ticket = p.ticket, .text = try a.dupe(u8, p.text) } },
        .tool_started => |s| .{ .tool_started = .{ .ticket = s.ticket, .name = try a.dupe(u8, s.name), .parent = s.parent } },
        .turn_finished => |f| .{ .turn_finished = .{ .turn = f.turn, .outcome = f.outcome, .text = try a.dupe(u8, f.text), .unprocessed = try a.dupe(InputId, f.unprocessed) } },
        else => pe,
    };
}

/// Only a finalized, syntactically valid call can become a paired rejection.
pub fn copyStoredResult(self: *Thread, value: Result) !Result {
    var result = value;
    if (result.image == null) if (result.image_ref) |iref| {
        if (self.blob_store.blobs.get(iref.digest.bytes)) |blob| {
            result.image = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = blob.bytes };
        }
    };
    if (result.image) |supplied| {
        const image = try model_mod.Image.inspect(supplied.data) orelse return error.InvalidImage;
        if (image.format != supplied.format or image.width != supplied.width or image.height != supplied.height)
            return error.InvalidImage;
    }
    if (result.output_path) |path| result.output_path = try copyOutputPath(self.gpa, path);
    errdefer if (result.output_path) |p| self.gpa.free(p);
    result.text = try self.gpa.dupe(u8, result.text);
    errdefer self.gpa.free(result.text);
    if (result.image) |*image| image.data = try self.gpa.dupe(u8, image.data);
    return result;
}

pub fn hydrateSlotResult(self: *Thread, a: Allocator, value: Result) !Result {
    var res = value;
    if (res.image == null) if (res.image_ref) |iref| {
        if (self.blob_store.blobs.get(iref.digest.bytes)) |blob| {
            res.image = .{ .format = iref.format, .width = iref.width, .height = iref.height, .data = try a.dupe(u8, blob.bytes) };
        }
    };
    res.text = try a.dupe(u8, res.text);
    if (res.output_path) |p| res.output_path = try copyOutputPath(a, p);
    return res;
}

pub fn cloneMessage(self: *Thread, a: Allocator, msg: Message) !Message {
    return switch (msg) {
        .user => |u| .{ .user = .{ .id = u.id, .text = try a.dupe(u8, u.text), .pipe_offset = u.pipe_offset } },
        .assistant => |t| .{ .assistant = try a.dupe(u8, t) },
        .call => |c| .{ .call = .{
            .id = c.id,
            .action = try copyAction(a, c.action),
            .origin = if (c.origin) |o| try o.copy(a) else null,
        } },
        .result => |r| .{ .result = .{
            .id = r.id,
            .value = try copyStoredResult(self, r.value),
            .batch_end = r.batch_end,
        } },
        .reply => |rep| .{ .reply = try model_mod.Reply.copy(a, rep.binding, try a.dupe(u8, rep.text), rep.items) },
    };
}
