//! Application-side runtime contract, readonly profile access, and UI projections.

mod connection;
mod endpoint;
mod facade;
pub mod ipc;
#[cfg(target_os = "macos")]
pub mod launchd;
mod models;
#[cfg(unix)]
pub mod proc_os;
pub mod profile;
pub mod reactive;
mod reader;
#[doc(hidden)]
pub mod records;
pub mod timeline;
#[cfg(unix)]
pub mod ui_os;
pub mod workspace;

pub use endpoint::SyncEndpoint;
pub use facade::{Backend, BackendConnection, RuntimeHandle};
pub use ipc::{RuntimeEvent, RuntimeOp, RuntimeReply};
pub use models::{ModelInfo, NewThread, PeerTunnelConfig, TurnOutcome};
pub use profile::{DeviceGrant, DeviceRequest};
pub use reader::{LocalReader, ReadProfile, ThreadWatches};
pub use siphon_store::DeviceId;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] siphon_store::StoreError),
    #[error(transparent)]
    Db(#[from] siphon_db::DbError),
    #[error(transparent)]
    Durable(#[from] siphon_durable::DurableError),
    #[error(transparent)]
    Membership(#[from] siphon_store::AuthError),
    #[error(transparent)]
    ScopeKey(#[from] siphon_store::KeyError),
    #[error(transparent)]
    Agent(#[from] octoii_core::agent::AgentError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("initialize a local profile with octoii init")]
    Uninitialized,
    #[error("the local identity file has an invalid format")]
    InvalidIdentity,
    #[error("invalid device enrollment: {0}")]
    InvalidEnrollment(&'static str),
    #[error("no signed roster is available for the scope")]
    MissingScopeRoster,
    #[error("the device is not authorized by the current scope roster")]
    DeviceNotAuthorized,
    #[error("thread {0} does not exist")]
    UnknownThread(String),
    #[error("artifact {0} does not exist")]
    UnknownArtifact(String),
    #[error("artifact file {0} does not exist")]
    UnknownArtifactFile(String),
    #[error("workspace {0} does not exist")]
    UnknownWorkspace(String),
    #[error("This vault label is already in use.")]
    SecretLabelTaken,
    #[error("invalid configured tool service: {0}")]
    InvalidService(&'static str),
    #[error("the local runtime worker has stopped")]
    RuntimeStopped,
    #[error("the daemon is unavailable at {0}")]
    DaemonUnavailable(std::path::PathBuf),
    #[error("{0}")]
    Rejected(String),
    #[error(transparent)]
    ApprovalPresence(#[from] ipc::ApprovalPresenceError),
    #[error("Hub publication is fenced through {cutoff_ms} ms. Retry sync after that cutoff.")]
    GcPublicationFenced { cutoff_ms: u64 },
    #[error("use an HTTP(S), WebSocket, or tcp://IP:PORT sync endpoint")]
    InvalidSyncEndpoint,
    #[error("projection failed: {0}")]
    Projection(&'static str),
    #[error("invalid runtime response: {0}")]
    DaemonProtocol(&'static str),
    #[error(
        "daemon protocol {actual} ({build}) differs from client protocol {expected}. Restart the daemon with the matching build"
    )]
    DaemonProtocolVersion {
        expected: u32,
        actual: u32,
        build: String,
    },
    #[error("this runtime is embedded in the current process")]
    NotDaemonRuntime,
}

impl From<ipc::OperationError> for Error {
    fn from(error: ipc::OperationError) -> Self {
        match error {
            ipc::OperationError::UnknownThread(thread) => Self::UnknownThread(thread),
            ipc::OperationError::SecretLabelTaken => Self::SecretLabelTaken,
            ipc::OperationError::Rejected(message) => Self::Rejected(message),
            ipc::OperationError::InvalidSyncEndpoint => Self::InvalidSyncEndpoint,
            ipc::OperationError::ApprovalPresence(error) => Self::ApprovalPresence(error),
            ipc::OperationError::GcPublicationFenced { cutoff_ms } => {
                Self::GcPublicationFenced { cutoff_ms }
            }
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
