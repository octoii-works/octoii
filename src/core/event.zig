//! RFC-0002 §2.2 & RFC-0001 §3: Ordered monotonic-`seq` kernel event stream vocabulary (`events.watch`).

const std = @import("std");
const ids = @import("ids.zig");
const session = @import("session.zig");
const proc = @import("proc.zig");
const ask = @import("ask.zig");

pub const EventSubId = ids.EventSubId;

/// Typed microkernel state transitions (RFC-0002 §2.2 + RFC-0001 §3).
pub const KernelEventKind = union(enum) {
    session_updated: struct {
        session_id: ids.SessionId,
        rev: u64,
        status: session.SessionStatus,
    },
    proc_started: struct {
        instance: ids.ProcInstance,
        session_id: ids.SessionId,
        program: []const u8,
    },
    proc_activity: struct {
        instance: ids.ProcInstance,
        session_id: ids.SessionId,
        activity: proc.ProcActivity,
    },
    proc_resume_updated: struct {
        instance: ids.ProcInstance,
        session_id: ids.SessionId,
        tool: []const u8,
        resume_id: []const u8,
    },
    proc_exited: struct {
        instance: ids.ProcInstance,
        session_id: ids.SessionId,
        code: ?i32,
        reason: proc.ExitReason,
    },
    queue_enqueued: struct {
        session_id: ids.SessionId,
        target: ?ids.ProcInstance,
        item_id: ids.QueueItemId,
    },
    queue_delivered: struct {
        session_id: ids.SessionId,
        target: ids.ProcInstance,
        item_id: ids.QueueItemId,
    },
    ask_opened: struct {
        ask: ask.AskRequest,
    },
    ask_replied: struct {
        id: ids.AskId,
        session_id: ids.SessionId,
        status: ask.AskStatus,
        approver: ids.ActorId,
    },
    artifact_stored: struct {
        session_id: ids.SessionId,
        hash_hex: []const u8,
        size_bytes: u64,
        mime: []const u8,
    },
    node_synced: struct {
        peer: ids.NodeId,
        session_id: ?ids.SessionId,
        latest_seq: u64,
    },
    node_pressure: struct {
        disk: proc.PressureLevel,
        memory: proc.PressureLevel,
        cpu_io: proc.PressureLevel,
    },
    osc7901_message: struct {
        instance: ids.ProcInstance,
        session_id: ids.SessionId,
        message_id: []const u8,
        op: []const u8,
        to: ?[]const u8 = null,
        body: ?[]const u8 = null,
        body_ref: ?[]const u8 = null,
    },
};

/// Single ordered event published on the microkernel event bus.
pub const KernelEvent = struct {
    /// Strictly monotonic 1-based sequence number assigned by the daemon.
    seq: u64,
    timestamp_ms: u64,
    actor: ids.ActorId,
    /// Optional owning session used for scope filtering and grant enforcement.
    session_id: ?ids.SessionId = null,
    kind: KernelEventKind,

    pub fn kindName(self: KernelEvent) []const u8 {
        return @tagName(self.kind);
    }
};

test "KernelEvent covers RFC-0002 §2.2 and RFC-0001 §3 event variants" {
    const ev: KernelEvent = .{
        .seq = 1,
        .timestamp_ms = 1234,
        .actor = ids.ActorId.fromBytes(@splat(0xaa)),
        .session_id = ids.SessionId.fromBytes(@splat(0xbb)),
        .kind = .{
            .session_updated = .{
                .session_id = ids.SessionId.fromBytes(@splat(0xbb)),
                .rev = 1,
                .status = .active,
            },
        },
    };
    try std.testing.expectEqualStrings("session_updated", ev.kindName());
    try std.testing.expectEqual(@as(usize, 13), @typeInfo(KernelEventKind).@"union".field_names.len);
}
