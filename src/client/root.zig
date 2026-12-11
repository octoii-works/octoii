//! Octoii `octoii/v1` transport-agnostic client SDK (UDS + E2EE QUIC).

const std = @import("std");

pub const client = @import("client.zig");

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

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(client);
}
