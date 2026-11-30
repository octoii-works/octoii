//! Signed Siphon Hub RPC over HTTP, WebSocket, TCP and authenticated peer sessions.
mod store;
mod transport;
mod wire;

pub(crate) use store::{HubBlobAccess, verify_local_graph};
pub use transport::{
    HubClient, new_audience, read_hub_message, receive_peer_message, send_peer_message,
    unix_millis, write_hub_message,
};
pub(crate) use transport::{HubCredential, HubSession};
pub use wire::{AUDIENCE_REQUEST, HubReply, HubRequest, MAX_HUB_MESSAGE};

#[cfg(test)]
pub(crate) mod tests;
