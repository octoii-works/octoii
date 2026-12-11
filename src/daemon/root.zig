//! Octoii Phase 3A microkernel daemon runtime:
//! - Linear-time Thompson NFA `proc.grep` engine (`grep.zig`)
//! - Native `ghostty-vt 1.0.2` PTY runner + `OscStreamFilter` + `FrameBatcher` (`pty.zig`)
//! - Headless `ProcIo.pipe` runner (`pipe.zig`)
//! - Cross-platform host resource pressure probe (`pressure.zig`)
//! - Ring 0 `Microkernel` state machine & 11-family RPC dispatcher (`kernel.zig`)

const std = @import("std");

pub const grep = @import("grep.zig");
pub const pty = @import("pty.zig");
pub const pipe = @import("pipe.zig");
pub const pressure = @import("pressure.zig");
pub const kernel = @import("kernel.zig");

pub const PtyProc = pty.PtyProc;
pub const PipeProc = pipe.PipeProc;
pub const PressureSnapshot = pressure.PressureSnapshot;
pub const PressureProbe = pressure.PressureProbe;
pub const SystemPressureProbe = pressure.SystemPressureProbe;
pub const MockPressureProbe = pressure.MockPressureProbe;

pub const CallerContext = kernel.CallerContext;
pub const MicrokernelConfig = kernel.MicrokernelConfig;
pub const DispatchResult = kernel.DispatchResult;
pub const Microkernel = kernel.Microkernel;

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(grep);
    std.testing.refAllDecls(pty);
    std.testing.refAllDecls(pipe);
    std.testing.refAllDecls(pressure);
    std.testing.refAllDecls(kernel);
}
