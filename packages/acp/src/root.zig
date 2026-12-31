//! Bidirectional ACP v2 protocol package (wire + transport + Client + Agent).
pub const framing = @import("framing.zig");
pub const protocol = @import("protocol.zig");
pub const session_state = @import("session_state.zig");
pub const transport = @import("transport.zig");
pub const client = @import("client.zig");
pub const agent = @import("agent.zig");

pub const Transport = transport.Transport;
pub const MemoryTransport = transport.MemoryTransport;
pub const StdioTransport = transport.StdioTransport;
pub const ChildProcessTransport = transport.ChildProcessTransport;
pub const Client = client.Client;
pub const Agent = agent.Agent;
pub const SessionState = session_state.SessionState;

test {
    _ = framing;
    _ = protocol;
    _ = session_state;
    _ = @import("tests.zig");
}
