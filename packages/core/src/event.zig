//! Ordered observations for the Thread.
const ids = @import("ids.zig");
const msg = @import("message.zig");
const stream = @import("model/stream.zig");
const storage = @import("storage.zig");

pub const Receipt = struct { entry: ids.EntryId, turn: ids.EntryId };
pub const InputError = struct {
    kind: enum { invalid_input, input_too_large, request_conflict, cancelling, discovery, storage },
    message: []const u8,
};

pub const Event = union(enum) {
    compaction_start: ids.Ticket,
    compaction_end: storage.TurnStatus,
    input_accepted: Receipt,
    input_rejected: InputError,
    committed: struct { position: storage.Position, entries: []const storage.Entry, attachments: []const storage.Attachment = &.{} },
    turn_start: ids.EntryId,
    turn_end: storage.TurnEnd,
    tool_update: @import("tools.zig").Progress,
    binding_required: struct { ticket: ids.Ticket, name: []const u8 },
    tool_start: ids.Ticket,
    tool_end: struct { ticket: ids.Ticket, status: @import("tools.zig").ToolStatus },
    retry_start: struct { ticket: ids.Ticket, due_ms: u64 },
    retry_end: ids.Ticket,
    step_start: ids.Ticket,
    step_end: struct { ticket: ids.Ticket, status: storage.TurnStatus },
    message_start: struct { id: ids.EntryId, ticket: ids.Ticket, role: @import("std").meta.Tag(msg.Message) },
    message_update: struct { id: ids.EntryId, ticket: ids.Ticket, delta: stream.Delta },
    message_end: struct { id: ids.EntryId, ticket: ids.Ticket, message: msg.Message },
};
