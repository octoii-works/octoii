//! Octoii Phase 3A & 3B microkernel daemon runtime & transports:
//! - Linear-time Thompson NFA `proc.grep` engine (`grep.zig`)
//! - Native `ghostty-vt 1.0.2` PTY runner + `OscStreamFilter` + `FrameBatcher` (`pty.zig`)
//! - Headless `ProcIo.pipe` runner (`pipe.zig`)
//! - Cross-platform host resource pressure probe (`pressure.zig`)
//! - Ring 0 `Microkernel` state machine & 11-family RPC dispatcher (`kernel.zig`)
//! - Shared `octoii/v1` session state machine (`session_loop.zig`)
//! - Unix Domain Socket & E2EE QUIC transport servers (`uds.zig`, `quic.zig`)
//! - Unified `Daemon` & Pressure Guard orchestrator (`server.zig`)

const std = @import("std");

pub const grep = @import("grep.zig");
pub const pty = @import("pty.zig");
pub const pipe = @import("pipe.zig");
pub const pressure = @import("pressure.zig");
pub const kernel = @import("kernel.zig");
pub const session_loop = @import("session_loop.zig");
pub const uds = @import("uds.zig");
pub const holder = @import("holder.zig");
pub const quic = @import("quic.zig");
pub const server = @import("server.zig");

pub const PtyProc = pty.PtyProc;
pub const PipeProc = pipe.PipeProc;
pub const PressureSnapshot = pressure.PressureSnapshot;
pub const PressureProbe = pressure.PressureProbe;
pub const SystemPressureProbe = pressure.SystemPressureProbe;
pub const MockPressureProbe = pressure.MockPressureProbe;

pub const CallerContext = kernel.CallerContext;
pub const MicrokernelConfig = kernel.MicrokernelConfig;
pub const RevokeHook = kernel.RevokeHook;
pub const DispatchResult = kernel.DispatchResult;
pub const PushBatch = kernel.PushBatch;
pub const Microkernel = kernel.Microkernel;

pub const TransportAuth = session_loop.TransportAuth;
pub const FrameIo = session_loop.FrameIo;
pub const UdsServer = uds.UdsServer;
pub const UdsClient = uds.UdsClient;
pub const QuicServerConfig = quic.QuicServerConfig;
pub const QuicServer = quic.QuicServer;
pub const QuicClient = quic.QuicClient;
pub const DaemonConfig = server.DaemonConfig;
pub const Daemon = server.Daemon;

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(grep);
    std.testing.refAllDecls(pty);
    std.testing.refAllDecls(pipe);
    std.testing.refAllDecls(pressure);
    std.testing.refAllDecls(kernel);
    std.testing.refAllDecls(session_loop);
    std.testing.refAllDecls(uds);
    std.testing.refAllDecls(holder);
    std.testing.refAllDecls(quic);
    std.testing.refAllDecls(server);
}
