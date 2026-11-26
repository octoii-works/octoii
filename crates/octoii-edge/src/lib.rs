//! Octoii's opaque sync hub, native transports, and RemoteExec bridge.

mod hub;
#[cfg(not(target_arch = "wasm32"))]
pub use hub::HubCredential;
pub use hub::SyncHubHandler;

#[cfg(not(target_arch = "wasm32"))]
mod blob;
#[cfg(not(target_arch = "wasm32"))]
pub use blob::HubBlobAccess;

#[cfg(not(target_arch = "wasm32"))]
mod coordinated;
#[cfg(not(target_arch = "wasm32"))]
pub use coordinated::HubCoordinatedRefStore;

#[cfg(not(target_arch = "wasm32"))]
mod roster;
#[cfg(not(target_arch = "wasm32"))]
pub use roster::HubRosterVerifier;

#[cfg(not(target_arch = "wasm32"))]
mod transport;
#[cfg(not(target_arch = "wasm32"))]
pub use transport::EdgeSyncClient;
#[cfg(all(not(target_arch = "wasm32"), feature = "host"))]
pub use transport::{serve_sync_http, serve_sync_tcp};

#[cfg(not(target_arch = "wasm32"))]
mod tunnel;
#[cfg(not(target_arch = "wasm32"))]
pub use tunnel::{
    EXEC_ALPN, PeerSyncHandler, PeerSyncInbox, RosterAuthorizer, SYNC_ALPN, device_id, keypair,
    peer_id,
};

#[cfg(not(target_arch = "wasm32"))]
mod remote;
#[cfg(not(target_arch = "wasm32"))]
pub use remote::RemoteExecutor;
#[cfg(all(feature = "host", any(target_os = "macos", target_os = "linux")))]
pub use remote::{RemoteExecHandler, WorkspaceResolver};

#[derive(Debug, thiserror::Error)]
pub enum EdgeError {
    #[error("request is unauthorized")]
    Unauthorized,
    #[error("the remote head changed during synchronization")]
    Conflict,
    #[error("invalid edge protocol: {0}")]
    Protocol(&'static str),
    #[error("edge message exceeds the wire limit")]
    Oversized,
    #[error("edge request failed on the peer")]
    PeerFailure,
    #[error(transparent)]
    Store(#[from] siphon_store::StoreError),
    #[error(transparent)]
    Database(#[from] siphon_db::DbError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    WebSocket(#[from] Box<tokio_tungstenite::tungstenite::Error>),
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    Tunnel(#[from] octoii_tunnel::TunnelError),
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    Session(#[from] octoii_tunnel::SessionError),
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    Frame(#[from] octoii_tunnel::FrameError),
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    PeerKey(#[from] octoii_tunnel::KeyError),
}

pub type Result<T> = std::result::Result<T, EdgeError>;
