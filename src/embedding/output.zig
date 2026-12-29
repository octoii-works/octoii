//! Encode the ordered output once. Binary bodies stay in borrowed buffers.
const std = @import("std");
const api = @import("../embedding.zig");
const kernel = @import("../thread.zig");
const store = @import("../storage.zig");
const wire = @import("../message/wire.zig");
const msg = @import("../message.zig");
const model = @import("../model.zig");
const A = std.mem.Allocator;
const Text = []const u8;
const Json = std.json.Stringify;

const Encoder = struct {
    out: Json,
    index: usize = 0,
    files: ?[]store.Attachment = null,

    fn fields(self: *Encoder, data: anytype) anyerror!void {
        const info = @typeInfo(@TypeOf(data)).@"struct";
        inline for (info.field_names, info.field_types) |key, T| {
            const item = @field(data, key);
            if (@typeInfo(T) != .optional or item != null) {
                try self.out.objectField(comptime wire.key(key));
                if (comptime std.mem.eql(u8, key, "config_revision")) {
                    var digits: [20]u8 = undefined;
                    try self.out.write(try std.fmt.bufPrint(&digits, "{d}", .{item}));
                } else try self.value(item);
            }
        }
    }

    fn value(self: *Encoder, v: anytype) anyerror!void {
        const T = @TypeOf(v);
        const out = &self.out;
        if (T == store.Entry) return v.write(out);
        if (T == msg.Message) return wire.writeTagged(out, v, "role");
        if (T == store.Position) {
            var revision: [20]u8 = undefined;
            var offset: [20]u8 = undefined;
            return out.write(.{ .revision = try std.fmt.bufPrint(&revision, "{d}", .{v.revision}), .segment = v.segment, .offset = try std.fmt.bufPrint(&offset, "{d}", .{v.offset}) });
        }
        if (T == store.Attachment) {
            if (self.files) |files| files[self.index] = v;
            try out.write(.{ .index = self.index, .kind = v.kind, .digest = &std.fmt.bytesToHex(v.digest, .lower), .size = v.bytes.len, .path = v.path });
            self.index += 1;
            return;
        }
        if (T == store.Location or T == model.ModelRef or T == std.json.Value or T == Text) return out.write(v);
        switch (@typeInfo(T)) {
            .@"union" => {
                try out.beginObject();
                try out.objectField("type");
                try out.write(@tagName(v));
                switch (v) {
                    inline else => |data| {
                        if (@typeInfo(@TypeOf(data)) == .@"struct") {
                            try self.fields(data);
                        } else if (@TypeOf(data) != void) {
                            try out.objectField("value");
                            try self.value(data);
                        }
                    },
                }
                try out.endObject();
            },
            .@"struct" => {
                try out.beginObject();
                try self.fields(v);
                try out.endObject();
            },
            .optional => if (v) |item| try self.value(item) else try out.write(null),
            .array => try out.write(&std.fmt.bytesToHex(v, .lower)),
            .pointer => {
                try out.beginArray();
                for (v) |item| try self.value(item);
                try out.endArray();
            },
            else => try out.write(v),
        }
    }

    fn write(self: *Encoder, outputs: []const kernel.Output) !void {
        const out = &self.out;
        try out.beginObject();
        try out.objectField("wire");
        try out.write(api.wire_version);
        try out.objectField("storage");
        try out.write(api.storage_version);
        try out.objectField("outputs");
        try out.beginArray();
        for (outputs) |item| {
            try out.beginObject();
            try out.objectField(@tagName(item));
            switch (item) {
                inline else => |payload| try self.value(payload),
            }
            try out.endObject();
        }
        try out.endArray();
        try out.endObject();
    }
};

pub fn frame(a: A, outputs: []const kernel.Output) !struct { data: Text, files: []const store.Attachment } {
    var scratch: [2048]u8 = undefined;
    var measure = std.Io.Writer.Discarding.init(&scratch);
    var counter = Encoder{ .out = .{ .writer = &measure.writer } };
    try counter.write(outputs);
    const n = measure.fullCount();
    if (n > api.max_frame) return error.FrameTooLarge;
    const data = try a.alloc(u8, @intCast(n));
    errdefer a.free(data);
    const files = try a.alloc(store.Attachment, counter.index);
    errdefer a.free(files);
    var writer = std.Io.Writer.fixed(data);
    var encoder = Encoder{ .out = .{ .writer = &writer }, .files = files };
    try encoder.write(outputs);
    return .{ .data = data, .files = files };
}
