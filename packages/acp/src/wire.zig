//! Pure portable ACP v2 wire layer (Native + WASI, zero workspace dependencies).
pub const framing = @import("framing.zig");
pub const protocol = @import("protocol.zig");
pub const session_state = @import("session_state.zig");

test {
    _ = framing;
    _ = protocol;
    _ = session_state;
}
