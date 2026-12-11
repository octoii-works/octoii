//! Octoii open terminal protocols & semantic stream parsers (RFC-0000 & RFC-0001).

const std = @import("std");

pub const open_osc = @import("open_osc.zig");
pub const osc7900 = @import("osc7900.zig");
pub const osc7901 = @import("osc7901.zig");
pub const filter = @import("filter.zig");

pub const Osc133 = open_osc.Osc133;
pub const Osc133Phase = open_osc.Osc133Phase;
pub const Osc7 = open_osc.Osc7;
pub const Osc8 = open_osc.Osc8;
pub const Osc52 = open_osc.Osc52;
pub const Osc9_4 = open_osc.Osc9_4;
pub const ProgressState = open_osc.ProgressState;
pub const Osc7501 = open_osc.Osc7501;
pub const ProgramState = open_osc.ProgramState;
pub const Osc7577 = open_osc.Osc7577;

pub const Osc7900Event = osc7900.Osc7900Event;
pub const Osc7901Message = osc7901.Osc7901Message;
pub const Osc7901Op = osc7901.Osc7901Op;
pub const Osc7901Ref = osc7901.Osc7901Ref;

pub const MAX_OSC_FRAME_BYTES = filter.MAX_OSC_FRAME_BYTES;
pub const StreamEvent = filter.StreamEvent;
pub const FeedResult = filter.FeedResult;
pub const FilterConfig = filter.FilterConfig;
pub const OscStreamFilter = filter.OscStreamFilter;

test {
    std.testing.refAllDecls(@This());
}
