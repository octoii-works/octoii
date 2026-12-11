//! Octoii `octoii/v1` unified wire framing and microkernel RPC protocol (RFC-0002 & RFC-0005).

const std = @import("std");

pub const rpc = @import("rpc.zig");
pub const wire = @import("wire.zig");

pub const PROTOCOL_ALPN = wire.PROTOCOL_ALPN;
pub const PROTOCOL_VERSION = wire.PROTOCOL_VERSION;
pub const MAX_WIRE_FRAME_BYTES = wire.MAX_WIRE_FRAME_BYTES;

pub const Bytes = rpc.Bytes;
pub const TunnelPathKind = rpc.TunnelPathKind;
pub const HostProcSummary = rpc.HostProcSummary;
pub const NodeInfo = rpc.NodeInfo;
pub const NodeMetrics = rpc.NodeMetrics;
pub const PeerSyncState = rpc.PeerSyncState;
pub const NodeSyncStatus = rpc.NodeSyncStatus;
pub const EnvVar = rpc.EnvVar;
pub const SpawnProcRequest = rpc.SpawnProcRequest;
pub const ProcLifecycle = rpc.ProcLifecycle;
pub const ProcView = rpc.ProcView;
pub const FileSlice = rpc.FileSlice;
pub const ProcWaitReply = rpc.ProcWaitReply;
pub const ProcGrepReply = rpc.ProcGrepReply;
pub const PipeStream = rpc.PipeStream;
pub const PipeChunk = rpc.PipeChunk;
pub const TerminalAttached = rpc.TerminalAttached;
pub const EventSubscription = rpc.EventSubscription;
pub const RevokeTarget = rpc.RevokeTarget;
pub const RevocationEntry = rpc.RevocationEntry;
pub const HttpMethod = rpc.HttpMethod;
pub const HttpHeader = rpc.HttpHeader;
pub const VaultProxyRequest = rpc.VaultProxyRequest;
pub const VaultProxyReply = rpc.VaultProxyReply;
pub const RpcCall = rpc.RpcCall;
pub const RpcReply = rpc.RpcReply;

pub const RpcResult = wire.RpcResult;
pub const WireFrame = wire.WireFrame;
pub const ParsedFrame = wire.ParsedFrame;
pub const FrameEncodeError = wire.FrameEncodeError;
pub const FrameDecodeError = wire.FrameDecodeError;
pub const encodeFrame = wire.encodeFrame;
pub const encodeFrameWithLimit = wire.encodeFrameWithLimit;
pub const decodeFrame = wire.decodeFrame;
pub const decodeFrameWithOptions = wire.decodeFrameWithOptions;
pub const writeLengthPrefixedFrame = wire.writeLengthPrefixedFrame;
pub const readLengthPrefixedFrame = wire.readLengthPrefixedFrame;

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(rpc);
    std.testing.refAllDecls(wire);
}
