//! Octoii 120Hz low-latency terminal stream engine (RFC-0001, RFC-0002 & RFC-0005).

const std = @import("std");

pub const codec = @import("codec.zig");
pub const batcher = @import("batcher.zig");
pub const checkpoint = @import("checkpoint.zig");

pub const RAW_THRESHOLD_BYTES = codec.RAW_THRESHOLD_BYTES;
pub const COMPRESS_THRESHOLD_BYTES = codec.COMPRESS_THRESHOLD_BYTES;
pub const MAX_DECOMPRESSED_BYTES = codec.MAX_DECOMPRESSED_BYTES;
pub const WireEncoding = codec.WireEncoding;
pub const EncodedFrame = codec.EncodedFrame;
pub const encodePayload = codec.encodePayload;
pub const decodePayload = codec.decodePayload;

pub const SYNC_2026_TIMEOUT_MS = batcher.SYNC_2026_TIMEOUT_MS;
pub const BURST_BATCH_WINDOW_MS = batcher.BURST_BATCH_WINDOW_MS;
pub const MAX_BATCH_BYTES = batcher.MAX_BATCH_BYTES;
pub const FrameBatcher = batcher.FrameBatcher;

pub const VIEWPORT_FIRST_TARGET_BYTES = checkpoint.VIEWPORT_FIRST_TARGET_BYTES;
pub const VtModeBits = checkpoint.VtModeBits;
pub const CheckpointBuildParams = checkpoint.CheckpointBuildParams;
pub const ViewportCheckpoint = checkpoint.ViewportCheckpoint;
pub const HistoryPage = checkpoint.HistoryPage;

test {
    std.testing.refAllDecls(@This());
}
