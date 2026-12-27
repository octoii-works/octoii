//! RFC-0002 Model, Provider binding, Item semantics and positional stream assembly.
//! Only a completed, fully validated response may cross into tool admission.
const std = @import("std");
const ids = @import("ids.zig");
const Allocator = std.mem.Allocator;

pub const Image = @import("image.zig").Image;

pub const Purpose = enum { conversation, summary };

pub const Protocol = enum { responses, completions, external };

/// Stable provider identity attached to a Model. Credentials stay in the host.
pub const ProviderBinding = struct {
    name: []const u8 = "default",
    version: u32 = 1,
    protocol: Protocol = .external,
    identity: ids.Digest = @splat(0),

    pub fn validate(self: ProviderBinding) !void {
        if (self.name.len == 0 or self.name.len > 128 or self.version == 0 or
            !std.unicode.utf8ValidateSlice(self.name) or
            std.mem.findScalar(u8, self.name, '/') != null) return error.InvalidBinding;
    }

    pub fn effectiveIdentity(self: ProviderBinding, model_name: []const u8) ids.Digest {
        const zero: ids.Digest = @splat(0);
        if (!std.mem.eql(u8, &self.identity, &zero)) return self.identity;
        var h = std.crypto.hash.Blake3.init(.{});
        h.update(self.name);
        h.update(&[_]u8{0});
        var ver: [4]u8 = undefined;
        std.mem.writeInt(u32, &ver, self.version, .big);
        h.update(&ver);
        h.update(@tagName(self.protocol));
        h.update(&[_]u8{0});
        h.update(model_name);
        var out: ids.Digest = undefined;
        h.final(&out);
        return out;
    }

    pub fn copy(self: ProviderBinding, arena: Allocator) !ProviderBinding {
        try self.validate();
        return .{
            .name = try arena.dupe(u8, self.name),
            .version = self.version,
            .protocol = self.protocol,
            .identity = self.identity,
        };
    }
};

pub const Capabilities = struct {
    context_window: u32 = 128_000,
    max_output: ?u32 = null,
    image_input: bool = true,
    tools: bool = true,
    reasoning: bool = false,
};

/// Model descriptor bound to its Provider. Only Model is required to create a Thread.
pub const Model = struct {
    name: []const u8 = "default/model",
    provider: ProviderBinding = .{},
    capabilities: Capabilities = .{},
    reasoning: ?[]const u8 = null,

    pub fn validate(self: Model) !void {
        if (self.name.len == 0 or self.name.len > 512 or !std.unicode.utf8ValidateSlice(self.name))
            return error.InvalidModel;
        for (self.name) |c| if (c <= 32 or c == 127) return error.InvalidModel;
        try self.provider.validate();
        if (self.capabilities.context_window == 0) return error.InvalidModelLimit;
        if (self.reasoning) |effort| {
            if (effort.len == 0 or effort.len > 64 or !std.unicode.utf8ValidateSlice(effort))
                return error.InvalidReasoning;
        }
    }

    pub fn bindingIdentity(self: Model) ids.Digest {
        return self.provider.effectiveIdentity(self.name);
    }

    pub fn copy(self: Model, arena: Allocator) !Model {
        try self.validate();
        return .{
            .name = try arena.dupe(u8, self.name),
            .provider = try self.provider.copy(arena),
            .capabilities = self.capabilities,
            .reasoning = if (self.reasoning) |r| try arena.dupe(u8, r) else null,
        };
    }

    pub fn sameBinding(a: Model, b: Model) bool {
        return std.mem.eql(u8, &a.bindingIdentity(), &b.bindingIdentity()) and
            a.capabilities.image_input == b.capabilities.image_input and
            a.capabilities.tools == b.capabilities.tools and
            a.capabilities.context_window == b.capabilities.context_window and
            a.provider.version == b.provider.version and
            a.provider.protocol == b.provider.protocol and
            std.mem.eql(u8, a.provider.name, b.provider.name) and
            std.mem.eql(u8, a.name, b.name);
    }
};

pub const Call = struct { name: []const u8, arguments: []const u8 };

pub const Origin = struct {
    protocol: Protocol,
    provider: []const u8 = "",
    binding_version: u32 = 1,
    model: []const u8 = "",
    item_id: ?[]const u8 = null,
    call_id: ?[]const u8 = null,
    binding: ids.Digest = @splat(0),

    pub fn copy(self: Origin, arena: Allocator) !Origin {
        var out = self;
        if (self.provider.len > 128 or !std.unicode.utf8ValidateSlice(self.provider)) return error.InvalidIdentifier;
        if (self.model.len > 512 or !std.unicode.utf8ValidateSlice(self.model)) return error.InvalidIdentifier;
        out.provider = if (self.provider.len != 0) try arena.dupe(u8, self.provider) else "";
        out.model = if (self.model.len != 0) try arena.dupe(u8, self.model) else "";
        inline for (.{ "item_id", "call_id" }) |key| {
            if (@field(self, key)) |id| {
                if (id.len > 1024 or !std.unicode.utf8ValidateSlice(id)) return error.InvalidIdentifier;
                @field(out, key) = try arena.dupe(u8, id);
            }
        }
        return out;
    }
};

/// Input and output are inclusive counts. Cache and reasoning fields are
/// breakdowns, never additional context tokens.
pub const Usage = struct {
    total: ?u64 = null,
    input: ?u64 = null,
    output: ?u64 = null,
    reasoning: ?u64 = null,
    cached: ?u64 = null,
    cache_write: ?u64 = null,

    /// Incremental reports are distinct from cumulative provider snapshots.
    /// Apply atomically so overflow cannot partially change attempt accounting.
    pub fn add(self: *Usage, delta: Usage) !void {
        var next = self.*;
        inline for (@typeInfo(Usage).@"struct".field_names) |key| {
            if (@field(delta, key)) |n| @field(next, key) = try std.math.add(u64, @field(next, key) orelse 0, n);
        }
        self.* = next;
    }

    pub fn update(self: *Usage, snapshot: Usage) void {
        inline for (@typeInfo(Usage).@"struct".field_names) |key| {
            if (@field(snapshot, key)) |n| @field(self, key) = n;
        }
    }
};

pub const Part = struct {
    kind: enum { text, refusal, summary },
    text: []const u8,
};

pub const Item = struct {
    index: u16,
    id: ?[]const u8 = null,
    kind: enum { message, reasoning },
    parts: []const Part,
    encrypted_content: ?[]const u8 = null,
};

pub const Reply = struct {
    binding: ids.Digest,
    text: []const u8,
    items: []const Item,

    pub fn copy(arena: Allocator, binding: ids.Digest, text: []const u8, input: []const Item) !Reply {
        if (input.len > 128) return error.TooManyItems;
        const items = try arena.alloc(Item, input.len);
        var remaining: usize = Builder.max_bytes;
        var visible: usize = 0;
        for (input, items, 0..) |item, *out, i| {
            if (item.index >= 128 or (i > 0 and item.index <= items[i - 1].index) or item.parts.len > 64) return error.InvalidPosition;
            out.* = item;
            if (item.id) |id| {
                if (id.len > 1024) return error.InvalidIdentifier;
                out.id = try arena.dupe(u8, id);
            }
            if (item.encrypted_content) |token| {
                if (item.kind != .reasoning or token.len > remaining) return error.InvalidContinuation;
                remaining -= token.len;
                out.encrypted_content = try arena.dupe(u8, token);
            }
            const parts = try arena.alloc(Part, item.parts.len);
            for (item.parts, parts) |src, *dst| {
                if ((src.kind == .summary) != (item.kind == .reasoning) or src.text.len > remaining) return error.InvalidPart;
                remaining -= src.text.len;
                dst.kind = src.kind;
                if (src.kind == .summary) {
                    dst.text = try arena.dupe(u8, src.text);
                } else {
                    if (!std.mem.startsWith(u8, text[visible..], src.text)) return error.SnapshotMismatch;
                    dst.text = text[visible..][0..src.text.len];
                    visible += src.text.len;
                }
            }
            out.parts = parts;
        }
        if (visible != text.len) return error.SnapshotMismatch;
        return .{ .binding = binding, .text = text, .items = items };
    }
};

pub const Response = struct {
    text: []const u8 = "",
    calls: []const Call = &.{},
    origins: []const Origin = &.{},
    items: []const Item = &.{},
    refused: bool = false,
    usage: Usage = .{},
    usage_basis: ?u64 = null,
    /// Input of the final request alone when usage spans several continuations.
    context_tokens: ?u64 = null,
};

pub const StreamItemKind = enum { message, reasoning, function_call };
pub const DeltaKind = enum { text, refusal, reasoning, summary, arguments };
pub const PartRef = struct { index: u16 = 0, kind: DeltaKind };

pub const StreamItem = struct {
    kind: StreamItemKind,
    id: ?[]const u8 = null,
    call_id: ?[]const u8 = null,
    name: ?[]const u8 = null,
    encrypted_content: ?[]const u8 = null,
    text: ?[]const u8 = null,
    arguments: ?[]const u8 = null,
    refused: bool = false,
};

pub const FinishStatus = enum { completed, incomplete, failed, cancelled };

/// RFC-0002 normalized stream events for built-in adapters and external Providers.
pub const StreamEvent = union(enum) {
    began: struct { index: u16, item: StreamItem },
    delta: struct { index: u16, part: PartRef, text: []const u8 },
    ended: struct { index: u16, item: ?StreamItem = null },
    usage_delta: Usage,
    usage: struct { snapshot: Usage, context_tokens: ?u64 = null },
    finished: struct {
        status: FinishStatus = .completed,
        usage: ?Usage = null,
        context_tokens: ?u64 = null,
    },
};

/// Convenience event stream for simple unit fixtures and external providers.
pub const Event = union(enum) {
    text: []const u8,
    call: Call,
    arguments: []const u8,
    usage_delta: Usage,
    usage: struct { snapshot: Usage, context_tokens: ?u64 = null },
    completed,
    interrupted,
    stream: StreamEvent,
};

/// Positional RFC-0002 stream assembler. Enforces bounded output positions,
/// per-part accumulation, snapshot prefix verification and terminal atomicity.
pub const StreamAssembler = struct {
    pub const max_items = 128;
    pub const max_parts = 64;
    pub const max_bytes = 1024 * 1024;
    pub const max_arguments = 256 * 1024;
    pub const max_name = 256;
    pub const max_calls = 64;

    const PartBuffer = struct {
        kind: DeltaKind,
        data: std.ArrayList(u8) = .empty,
    };

    const Slot = struct {
        kind: StreamItemKind,
        id: ?[]u8 = null,
        call_id: ?[]u8 = null,
        name: ?[]u8 = null,
        encrypted_content: ?[]u8 = null,
        parts: [max_parts]?PartBuffer = @splat(null),
        part_count: usize = 0,
        ended: bool = false,

        fn deinit(self: *Slot, gpa: Allocator) void {
            if (self.id) |s| gpa.free(s);
            if (self.call_id) |s| gpa.free(s);
            if (self.name) |s| gpa.free(s);
            if (self.encrypted_content) |s| gpa.free(s);
            for (&self.parts) |*p| if (p.*) |*buf| buf.data.deinit(gpa);
        }
    };

    slots: [max_items]?*Slot = @splat(null),
    call_count: usize = 0,
    remaining: usize = max_bytes,
    closed: bool = false,
    usage: Usage = .{},
    context_tokens: ?u64 = null,
    output_arena: ?std.heap.ArenaAllocator = null,

    pub fn deinit(self: *StreamAssembler, gpa: Allocator) void {
        for (&self.slots) |*slot| if (slot.*) |s| {
            s.deinit(gpa);
            gpa.destroy(s);
        };
        if (self.output_arena) |arena| arena.deinit();
        self.* = .{};
    }

    fn consume(self: *StreamAssembler, n: usize) !void {
        if (n > self.remaining) return error.ResponseTooLarge;
        self.remaining -= n;
    }

    fn appendPart(self: *StreamAssembler, gpa: Allocator, slot: *Slot, ref: PartRef, text: []const u8) !void {
        if (ref.index >= max_parts) return error.InvalidPosition;
        switch (slot.kind) {
            .message => if (ref.kind != .text and ref.kind != .refusal) return error.InvalidPart,
            .reasoning => if (ref.kind != .summary and ref.kind != .reasoning) return error.InvalidPart,
            .function_call => if (ref.kind != .arguments or ref.index != 0) return error.InvalidPart,
        }
        if (slot.parts[ref.index]) |*existing| {
            if (existing.kind != ref.kind) return error.InvalidPart;
            if (ref.kind == .arguments and text.len > max_arguments - existing.data.items.len) return error.ResponseTooLarge;
            try self.consume(text.len);
            try existing.data.appendSlice(gpa, text);
        } else {
            if (ref.kind == .arguments and text.len > max_arguments) return error.ResponseTooLarge;
            try self.consume(text.len);
            var buf: std.ArrayList(u8) = .empty;
            errdefer buf.deinit(gpa);
            try buf.appendSlice(gpa, text);
            slot.parts[ref.index] = .{ .kind = ref.kind, .data = buf };
            slot.part_count += 1;
        }
    }

    fn closeSnapshot(self: *StreamAssembler, gpa: Allocator, slot: *Slot, ref: PartRef, full: []const u8) !void {
        if (slot.parts[ref.index]) |*existing| {
            if (existing.kind != ref.kind) return error.SnapshotMismatch;
            if (!std.mem.startsWith(u8, full, existing.data.items)) return error.SnapshotMismatch;
            const tail = full[existing.data.items.len..];
            if (ref.kind == .arguments and full.len > max_arguments) return error.ResponseTooLarge;
            try self.consume(tail.len);
            try existing.data.appendSlice(gpa, tail);
        } else {
            try self.appendPart(gpa, slot, ref, full);
        }
    }

    pub fn push(self: *StreamAssembler, gpa: Allocator, event: StreamEvent) !?Response {
        if (self.closed) return error.StreamClosed;
        errdefer self.closed = true;
        switch (event) {
            .usage_delta => |delta| try self.usage.add(delta),
            .usage => |report| {
                self.usage.update(report.snapshot);
                if (report.context_tokens) |n| self.context_tokens = n;
            },
            .began => |b| {
                if (b.index >= max_items) return error.InvalidPosition;
                if (self.slots[b.index] != null) return error.DuplicateItem;
                const slot = try gpa.create(Slot);
                slot.* = .{ .kind = b.item.kind };
                errdefer {
                    slot.deinit(gpa);
                    gpa.destroy(slot);
                }
                if (b.item.id) |id| {
                    if (id.len > 1024 or !std.unicode.utf8ValidateSlice(id)) return error.InvalidIdentifier;
                    slot.id = try gpa.dupe(u8, id);
                }
                if (b.item.call_id) |cid| {
                    if (cid.len > 1024 or !std.unicode.utf8ValidateSlice(cid)) return error.InvalidIdentifier;
                    slot.call_id = try gpa.dupe(u8, cid);
                }
                if (b.item.kind == .function_call) {
                    if (self.call_count >= max_calls) return error.TooManyCalls;
                    const name = b.item.name orelse return error.InvalidName;
                    if (name.len == 0 or name.len > max_name or !std.unicode.utf8ValidateSlice(name)) return error.InvalidName;
                    try self.consume(name.len);
                    slot.name = try gpa.dupe(u8, name);
                    self.call_count += 1;
                    if (b.item.arguments) |args| try self.appendPart(gpa, slot, .{ .index = 0, .kind = .arguments }, args);
                } else {
                    if (b.item.encrypted_content) |enc| {
                        if (b.item.kind != .reasoning) return error.InvalidContinuation;
                        try self.consume(enc.len);
                        slot.encrypted_content = try gpa.dupe(u8, enc);
                    }
                    if (b.item.text) |txt| {
                        const pk: DeltaKind = if (b.item.kind == .reasoning) .summary else if (b.item.refused) .refusal else .text;
                        try self.appendPart(gpa, slot, .{ .index = 0, .kind = pk }, txt);
                    }
                }
                self.slots[b.index] = slot;
            },
            .delta => |d| {
                if (d.index >= max_items) return error.InvalidPosition;
                const slot = self.slots[d.index] orelse return error.UnknownItem;
                if (slot.ended) return error.ClosedItem;
                try self.appendPart(gpa, slot, d.part, d.text);
            },
            .ended => |e| {
                if (e.index >= max_items) return error.InvalidPosition;
                const slot = self.slots[e.index] orelse return error.UnknownItem;
                if (slot.ended) return error.ClosedItem;
                if (e.item) |snap| {
                    if (snap.kind != slot.kind) return error.SnapshotMismatch;
                    if (snap.name) |n| if (slot.name == null or !std.mem.eql(u8, slot.name.?, n)) return error.SnapshotMismatch;
                    if (snap.arguments) |args| try self.closeSnapshot(gpa, slot, .{ .index = 0, .kind = .arguments }, args);
                    if (snap.text) |txt| {
                        const pk: DeltaKind = if (slot.kind == .reasoning) .summary else if (snap.refused) .refusal else .text;
                        try self.closeSnapshot(gpa, slot, .{ .index = 0, .kind = pk }, txt);
                    }
                    if (snap.encrypted_content) |enc| {
                        if (slot.kind != .reasoning) return error.SnapshotMismatch;
                        if (slot.encrypted_content) |prev| {
                            if (!std.mem.eql(u8, prev, enc)) return error.SnapshotMismatch;
                        } else {
                            try self.consume(enc.len);
                            slot.encrypted_content = try gpa.dupe(u8, enc);
                        }
                    }
                }
                slot.ended = true;
            },
            .finished => |fin| {
                if (fin.usage) |u| self.usage.update(u);
                if (fin.context_tokens) |c| self.context_tokens = c;
                self.closed = true;
                if (fin.status != .completed) return error.Interrupted;
                return try self.finalize(gpa);
            },
        }
        return null;
    }

    fn finalize(self: *StreamAssembler, gpa: Allocator) !Response {
        var arena = std.heap.ArenaAllocator.init(gpa);
        errdefer arena.deinit();
        const a = arena.allocator();
        var text: std.ArrayList(u8) = .empty;
        var calls: std.ArrayList(Call) = .empty;
        var origins: std.ArrayList(Origin) = .empty;
        var items: std.ArrayList(Item) = .empty;
        var refused = false;
        for (self.slots, 0..) |maybe_slot, idx| {
            const slot = maybe_slot orelse continue;
            if (!slot.ended) return error.Interrupted;
            switch (slot.kind) {
                .function_call => {
                    const args = if (slot.parts[0]) |p| p.data.items else "";
                    if (!std.unicode.utf8ValidateSlice(args) or !try std.json.validate(gpa, args))
                        return error.InvalidArguments;
                    try calls.append(a, .{
                        .name = try a.dupe(u8, slot.name.?),
                        .arguments = try a.dupe(u8, args),
                    });
                    try origins.append(a, .{
                        .protocol = .external,
                        .item_id = if (slot.id) |s| try a.dupe(u8, s) else null,
                        .call_id = if (slot.call_id) |s| try a.dupe(u8, s) else null,
                    });
                },
                .message, .reasoning => {
                    var parts: std.ArrayList(Part) = .empty;
                    for (slot.parts) |maybe_part| {
                        const part = maybe_part orelse continue;
                        if (part.kind == .reasoning) continue; // Private reasoning never published
                        if (!std.unicode.utf8ValidateSlice(part.data.items)) return error.InvalidText;
                        const duped = try a.dupe(u8, part.data.items);
                        if (slot.kind == .message) {
                            if (part.kind == .refusal) refused = true;
                            try text.appendSlice(a, duped);
                            try parts.append(a, .{ .kind = if (part.kind == .refusal) .refusal else .text, .text = duped });
                        } else {
                            try parts.append(a, .{ .kind = .summary, .text = duped });
                        }
                    }
                    try items.append(a, .{
                        .index = @intCast(idx),
                        .id = if (slot.id) |s| try a.dupe(u8, s) else null,
                        .kind = if (slot.kind == .reasoning) .reasoning else .message,
                        .parts = parts.items,
                        .encrypted_content = if (slot.encrypted_content) |s| try a.dupe(u8, s) else null,
                    });
                },
            }
        }
        if (refused and calls.items.len != 0) return error.Refused;
        self.output_arena = arena;
        return .{
            .text = text.items,
            .calls = calls.items,
            .origins = origins.items,
            .items = items.items,
            .refused = refused,
            .usage = self.usage,
            .context_tokens = self.context_tokens,
        };
    }
};

/// Simplified sequential builder that also delegates normalized StreamEvents
/// to StreamAssembler. Preserves exact byte-fragmented safety.
pub const Builder = struct {
    pub const max_bytes = StreamAssembler.max_bytes;
    pub const max_arguments = StreamAssembler.max_arguments;
    pub const max_name = StreamAssembler.max_name;
    pub const max_calls = StreamAssembler.max_calls;

    const Pending = struct {
        name: []const u8,
        arguments: std.ArrayList(u8) = .empty,
    };

    assembler: ?StreamAssembler = null,
    text: std.ArrayList(u8) = .empty,
    pending: std.ArrayList(Pending) = .empty,
    calls: []Call = &.{},
    remaining: usize = max_bytes,
    closed: bool = false,
    usage: Usage = .{},
    context_tokens: ?u64 = null,

    pub fn deinit(self: *Builder, gpa: Allocator) void {
        if (self.assembler) |*a| a.deinit(gpa);
        gpa.free(self.calls);
        for (self.pending.items) |*item| {
            gpa.free(item.name);
            item.arguments.deinit(gpa);
        }
        self.pending.deinit(gpa);
        self.text.deinit(gpa);
        self.* = undefined;
    }

    pub fn push(self: *Builder, gpa: Allocator, event: Event) !?Response {
        if (event == .stream) {
            if (self.closed) return error.StreamClosed;
            if (self.assembler == null) self.assembler = .{};
            const res = self.assembler.?.push(gpa, event.stream) catch |err| {
                self.usage = self.assembler.?.usage;
                self.closed = true;
                return err;
            };
            self.usage = self.assembler.?.usage;
            self.context_tokens = self.assembler.?.context_tokens;
            if (res != null) self.closed = true;
            return res;
        }
        if (self.closed) return error.StreamClosed;
        errdefer self.closed = true;
        switch (event) {
            .stream => unreachable,
            .interrupted => return error.Interrupted,
            .usage_delta => |delta| try self.usage.add(delta),
            .usage => |report| {
                self.usage.update(report.snapshot);
                if (report.context_tokens) |n| self.context_tokens = n;
            },
            .completed => {
                self.closed = true;
                if (!std.unicode.utf8ValidateSlice(self.text.items)) return error.InvalidText;
                self.calls = try gpa.alloc(Call, self.pending.items.len);
                for (self.pending.items, self.calls) |item, *call| {
                    const args = item.arguments.items;
                    if (!try std.json.validate(gpa, args)) return error.InvalidArguments;
                    call.* = .{ .name = item.name, .arguments = args };
                }
                return .{ .text = self.text.items, .calls = self.calls, .usage = self.usage, .context_tokens = self.context_tokens };
            },
            .text => |bytes| {
                if (bytes.len > self.remaining) return error.ResponseTooLarge;
                try self.text.appendSlice(gpa, bytes);
                self.remaining -= bytes.len;
            },
            .call => |call| {
                if (self.pending.items.len >= max_calls) return error.TooManyCalls;
                if (call.name.len == 0 or call.name.len > max_name or
                    !std.unicode.utf8ValidateSlice(call.name)) return error.InvalidName;
                if (call.name.len > self.remaining or call.arguments.len > self.remaining - call.name.len or
                    call.arguments.len > max_arguments) return error.ResponseTooLarge;
                try self.pending.ensureUnusedCapacity(gpa, 1);
                self.pending.appendAssumeCapacity(.{ .name = try gpa.dupe(u8, call.name) });
                self.remaining -= call.name.len;
                try self.appendArguments(gpa, call.arguments);
            },
            .arguments => |bytes| try self.appendArguments(gpa, bytes),
        }
        return null;
    }

    fn appendArguments(self: *Builder, gpa: Allocator, bytes: []const u8) !void {
        const items = self.pending.items;
        if (items.len == 0) return error.UnexpectedArguments;
        const args = &items[items.len - 1].arguments;
        if (bytes.len > self.remaining or bytes.len > max_arguments - args.items.len)
            return error.ResponseTooLarge;
        try args.appendSlice(gpa, bytes);
        self.remaining -= bytes.len;
    }
};

const testing = std.testing;

test "Model carries its own Provider binding and deterministic identity" {
    const m: Model = .{
        .name = "local/demo",
        .provider = .{ .name = "local", .version = 2, .protocol = .responses },
        .capabilities = .{ .context_window = 64_000, .image_input = false },
    };
    try m.validate();
    const id1 = m.bindingIdentity();
    const id2 = m.bindingIdentity();
    try testing.expectEqual(id1, id2);
    var m2 = m;
    m2.provider.version = 3;
    try testing.expect(!std.mem.eql(u8, &id1, &m2.bindingIdentity()));
}

test "StreamAssembler preserves interleaved parts, verifies end snapshots and rejects truncation" {
    const gpa = testing.allocator;
    var asm_: StreamAssembler = .{};
    defer asm_.deinit(gpa);
    _ = try asm_.push(gpa, .{ .began = .{ .index = 0, .item = .{ .kind = .message } } });
    _ = try asm_.push(gpa, .{ .began = .{ .index = 1, .item = .{ .kind = .function_call, .name = "read", .call_id = "dup" } } });
    _ = try asm_.push(gpa, .{ .began = .{ .index = 2, .item = .{ .kind = .function_call, .name = "read", .call_id = "dup" } } });
    _ = try asm_.push(gpa, .{ .delta = .{ .index = 0, .part = .{ .index = 0, .kind = .text }, .text = "A" } });
    _ = try asm_.push(gpa, .{ .delta = .{ .index = 1, .part = .{ .index = 0, .kind = .arguments }, .text = "{\"path\":" } });
    _ = try asm_.push(gpa, .{ .delta = .{ .index = 0, .part = .{ .index = 1, .kind = .text }, .text = "B" } });
    _ = try asm_.push(gpa, .{ .delta = .{ .index = 2, .part = .{ .index = 0, .kind = .arguments }, .text = "{\"path\":\"b\"}" } });
    _ = try asm_.push(gpa, .{ .ended = .{ .index = 2 } });
    _ = try asm_.push(gpa, .{ .ended = .{ .index = 1, .item = .{ .kind = .function_call, .name = "read", .arguments = "{\"path\":\"a\"}" } } });
    _ = try asm_.push(gpa, .{ .ended = .{ .index = 0 } });
    const resp = (try asm_.push(gpa, .{ .finished = .{ .status = .completed, .usage = .{ .input = 10, .output = 5 } } })).?;
    try testing.expectEqualStrings("AB", resp.text);
    try testing.expectEqual(2, resp.calls.len);
    try testing.expectEqualStrings("{\"path\":\"a\"}", resp.calls[0].arguments);
    try testing.expectEqualStrings("{\"path\":\"b\"}", resp.calls[1].arguments);
    try testing.expectEqual(10, resp.usage.input.?);
    try testing.expectError(error.StreamClosed, asm_.push(gpa, .{ .finished = .{ .status = .completed } }));

    // Snapshot mismatch rejects the attempt
    var bad: StreamAssembler = .{};
    defer bad.deinit(gpa);
    _ = try bad.push(gpa, .{ .began = .{ .index = 0, .item = .{ .kind = .function_call, .name = "write" } } });
    _ = try bad.push(gpa, .{ .delta = .{ .index = 0, .part = .{ .index = 0, .kind = .arguments }, .text = "{\"a\":1" } });
    try testing.expectError(error.SnapshotMismatch, bad.push(gpa, .{ .ended = .{ .index = 0, .item = .{ .kind = .function_call, .name = "write", .arguments = "{\"b\":2}" } } }));
}

fn fragmented(gpa: Allocator) !void {
    var b: Builder = .{};
    defer b.deinit(gpa);
    var name = "read".*;
    var initial = "{".*;
    try testing.expect(try b.push(gpa, .{ .call = .{ .name = &name, .arguments = &initial } }) == null);
    name[0] = 'x';
    initial[0] = 'x';
    for ("你好") |byte| {
        var tmp = [1]u8{byte};
        try testing.expect(try b.push(gpa, .{ .text = &tmp }) == null);
        tmp[0] = 0;
    }
    for ("\"path\":\"中文\"}") |byte| {
        var tmp = [1]u8{byte};
        try testing.expect(try b.push(gpa, .{ .arguments = &tmp }) == null);
        tmp[0] = 0;
    }
    try testing.expect(try b.push(gpa, .{ .call = .{ .name = "read", .arguments = "{}" } }) == null);
    const result = (try b.push(gpa, .completed)).?;
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
    try testing.expectError(error.StreamClosed, b.push(gpa, .{ .text = "late" }));
    try testing.expectEqualStrings("你好", result.text);
    try testing.expectEqual(2, result.calls.len);
    try testing.expectEqualStrings("read", result.calls[0].name);
    try testing.expectEqualStrings("{\"path\":\"中文\"}", result.calls[0].arguments);
    try testing.expectEqualStrings("{}", result.calls[1].arguments);
}

test "fragmented input is owned and published once, with cleanup at every allocation failure" {
    try testing.checkAllAllocationFailures(testing.allocator, fragmented, .{});
}

test "interruption discards even syntactically complete calls" {
    const gpa = testing.allocator;
    var b: Builder = .{};
    defer b.deinit(gpa);
    try testing.expect(try b.push(gpa, .{ .call = .{ .name = "read", .arguments = "{}" } }) == null);
    try testing.expectError(error.Interrupted, b.push(gpa, .interrupted));
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
}

test "a truncated last argument invalidates the batch" {
    const gpa = testing.allocator;
    var b: Builder = .{};
    defer b.deinit(gpa);
    for ([_][]const u8{ "{}", "{" }) |args|
        try testing.expect(try b.push(gpa, .{ .call = .{ .name = "read", .arguments = args } }) == null);
    try testing.expectError(error.InvalidArguments, b.push(gpa, .completed));
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
}

test "unexpected delta and cumulative size overflow close the stream" {
    const gpa = testing.allocator;
    var orphan: Builder = .{};
    defer orphan.deinit(gpa);
    try testing.expectError(error.UnexpectedArguments, orphan.push(gpa, .{ .arguments = "{}" }));
    try testing.expectError(error.StreamClosed, orphan.push(gpa, .completed));

    var b: Builder = .{};
    defer b.deinit(gpa);
    const chunk: [4096]u8 = @splat(97);
    for (0..Builder.max_bytes / chunk.len) |_|
        try testing.expect(try b.push(gpa, .{ .text = &chunk }) == null);
    try testing.expectError(error.ResponseTooLarge, b.push(gpa, .{ .text = "x" }));
    try testing.expectError(error.StreamClosed, b.push(gpa, .completed));
}
