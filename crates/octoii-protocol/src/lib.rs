//! Unified `octoii/v1` RPC and terminal streaming wire protocol (RFC-0002 & RFC-0005).
//!
//! Pure, deterministic, zero-I/O crate shared by `octoii-daemon`, `octoii-client`,
//! `octoii-ffi`, and `octoii-cli`.

#![forbid(unsafe_code)]

pub mod rpc;
pub mod wire;

pub use octoii_core::{
    ArtifactBlob, ArtifactMeta, DeliveryMode, GrepMatch, GrepQuery, GrepSpan, ProcIo,
    ProcReadSnapshot, QueueItem, QueueItemId, QueueItemStatus, StopSignal,
};
pub use rpc::{
    EventSubscription, FileSlice, NodeInfo, NodeMetrics, OpenAskRequest, PipeChunk, ProcStateView,
    ProcView, RpcCall, RpcReply, SendProcMessageRequest, SpawnProcRequest, TerminalAttached,
    TerminalStreamEvent,
};
pub use wire::{
    MAX_FRAME_BYTES, PROTOCOL_ALPN, PROTOCOL_FEATURES, PROTOCOL_VERSION, WireError, WireFrame,
    decode_frame, encode_frame,
};
