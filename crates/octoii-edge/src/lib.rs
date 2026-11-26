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
pub use transport::{EdgeSyncClient, PeerSyncConnection, receive_sync_frame, send_sync_frame};

#[cfg(not(target_arch = "wasm32"))]
mod remote;
#[cfg(all(not(target_arch = "wasm32"), feature = "host"))]
pub use remote::RemoteExecServer;
#[cfg(not(target_arch = "wasm32"))]
pub use remote::RemoteExecutor;
#[cfg(not(target_arch = "wasm32"))]
pub use rustls;
#[cfg(all(not(target_arch = "wasm32"), feature = "host"))]
pub use transport::{serve_sync_http, serve_sync_tcp};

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
}

pub type Result<T> = std::result::Result<T, EdgeError>;
