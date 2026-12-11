//! Octoii `octoii/v1` transport-agnostic client SDK (UDS + E2EE QUIC).

const std = @import("std");

pub const client = @import("client.zig");
pub const outbox = @import("outbox.zig");

pub const OctoiiClient = client.OctoiiClient;
pub const ConnectOptions = client.ConnectOptions;
pub const ClientError = client.ClientError;
pub const Owned = client.Owned;
pub const OwnedRpcResult = client.OwnedRpcResult;
pub const TerminalHandle = client.TerminalHandle;
pub const TerminalEvent = client.TerminalEvent;
pub const TerminalEventKind = client.TerminalEventKind;
pub const EventStreamHandle = client.EventStreamHandle;
pub const OwnedKernelEvent = client.OwnedKernelEvent;

pub const Outbox = outbox.Outbox;
pub const OutboxEntry = outbox.OutboxEntry;
pub const OutboxAction = outbox.OutboxAction;
pub const OutboxSnapshot = outbox.OutboxSnapshot;
pub const FlushSummary = outbox.FlushSummary;

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(client);
    std.testing.refAllDecls(outbox);
}
