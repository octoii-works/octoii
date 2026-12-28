//! Committed facts and logical positions shared with memory-only hosts.
const std = @import("std");
const ids = @import("ids.zig");
const msg = @import("message.zig");
const model = @import("model.zig");
const wire = @import("message/wire.zig");

pub const Position = struct {
    revision: u64 = 0,
    segment: u32 = 1,
    offset: u64 = 0,

    pub fn advance(self: Position, entries: []const Entry) !Position {
        var bytes: u64 = 0;
        for (entries) |entry| bytes = try std.math.add(u64, bytes, try entry.lineSize());
        var next = self;
        next.revision = try std.math.add(u64, self.revision, 1);
        if (self.offset != 0 and bytes != 0 and try std.math.add(u64, self.offset, bytes) > 8 * 1024 * 1024) {
            next.segment = try std.math.add(u32, self.segment, 1);
            next.offset = 0;
        }
        next.offset = try std.math.add(u64, next.offset, bytes);
        return next;
    }
};

pub const TurnStatus = enum { completed, failed, cancelled };
pub const TurnEnd = struct {
    turn: ids.EntryId,
    status: TurnStatus,
    unprocessed: []const ids.EntryId = &.{},
};

pub const Entry = struct {
    id: ids.EntryId,
    timestamp: u64,
    turn: ?ids.EntryId,
    request_id: ?ids.RequestId = null,
    data: union(enum) {
        message: msg.Message,
        turn_end: TurnEnd,
        usage: struct { ticket: ids.Ticket, model: model.ModelRef, usage: model.Usage },
    },

    fn lineSize(self: Entry) !u64 {
        var scratch: [256]u8 = undefined;
        var counter = std.Io.Writer.Discarding.init(&scratch);
        var out: std.json.Stringify = .{ .writer = &counter.writer };
        try out.beginObject();
        try out.objectField("id");
        try out.write(self.id);
        try out.objectField("timestamp");
        try out.write(self.timestamp);
        try out.objectField("type");
        try out.write(@tagName(self.data));
        if (self.turn) |turn| {
            try out.objectField("turn");
            try out.write(turn);
        }
        if (self.request_id) |key| {
            try out.objectField("requestId");
            try out.write(key);
        }
        switch (self.data) {
            .message => |m| {
                try out.objectField("message");
                try wire.writeTagged(&out, m, "role");
            },
            .turn_end => |end| {
                try out.objectField("status");
                try out.write(end.status);
                if (end.unprocessed.len != 0) {
                    try out.objectField("unprocessed");
                    try out.write(end.unprocessed);
                }
            },
            .usage => |attempt| {
                try out.objectField("callId");
                try out.write(attempt.ticket.id);
                try out.objectField("attempt");
                try out.write(attempt.ticket.attempt);
                try out.objectField("model");
                try out.write(attempt.model);
                try out.objectField("purpose");
                try out.write("conversation");
                try out.objectField("status");
                try out.write("failed");
                try out.objectField("usage");
                try out.beginObject();
                try wire.writeFields(&out, attempt.usage);
                try out.endObject();
            },
        }
        try out.endObject();
        return counter.fullCount() + 1;
    }
};
