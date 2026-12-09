//! Headless application controllers for the authenticated Octoii resident.

pub mod app;
#[cfg(unix)]
pub mod config_watcher;
pub mod live_entries;
pub mod runtime;
#[cfg(unix)]
pub mod session_host;
#[cfg(unix)]
pub mod settings_backend;
pub mod terminal;

pub use runtime::HostRuntime;

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[cfg(unix)]
    #[error(transparent)]
    Rpc(#[from] octoii_client::client::RpcClientError),
    #[error(transparent)]
    Terminal(#[from] terminal::TerminalStartError),
    #[error("host task ended: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("no active connection")]
    Disconnected,
    #[error("the terminal already has a controller")]
    TerminalBusy,
    #[error("the host operation timed out")]
    Timeout,
    #[error("invalid unified patch")]
    InvalidPatch,
    #[error("invalid resident reply")]
    InvalidReply,
    #[error("the platform does not provide this service")]
    Unsupported,
}

pub type Result<T> = std::result::Result<T, HostError>;
