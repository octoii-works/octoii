//! Runtime failures retain the native store evidence until they cross RPC.

use octoii_client::wire_storage::storage_error;
use octoii_core::GateError;
use octoii_protocol::{rpc::RpcError, window::WindowError};
use octoii_storage::StoreError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DaemonError {
    #[error(transparent)]
    Window(#[from] WindowError),
    #[error("Agent-OS authentication failed")]
    Unauthorized,
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{message}")]
    Host { message: String },
}

impl From<DaemonError> for RpcError {
    fn from(error: DaemonError) -> Self {
        match error {
            DaemonError::Window(error) => Self::Window(error),
            DaemonError::Unauthorized => Self::Unauthorized,
            DaemonError::Gate(error) => Self::Gate(error),
            DaemonError::Store(error) => Self::Store(storage_error(error)),
            DaemonError::Host { message } => Self::Host { message },
        }
    }
}
