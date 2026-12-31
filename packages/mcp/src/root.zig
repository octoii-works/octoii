//! Optional MCP client built on octoii_core and octoii_host.
pub const client = @import("client.zig");
pub const config = @import("config.zig");
pub const content = @import("content.zig");
pub const discovery = @import("discovery.zig");
pub const elicitation = @import("elicitation.zig");
pub const headers = @import("headers.zig");
pub const host = @import("host.zig");
pub const modern = @import("modern.zig");
pub const resources = @import("resources.zig");
pub const shared = @import("shared.zig");
pub const sse = @import("sse.zig");
pub const transport = @import("transport.zig");

pub const Client = client.Client;
pub const Elicitation = elicitation;

test {
    _ = client;
}
