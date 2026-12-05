//! Agent-OS client protocols and scoped read projections.
#[cfg(unix)]
pub mod desktop_reader;
pub mod ipc;
#[cfg(target_os = "macos")]
pub mod launchd;
#[cfg(unix)]
pub mod proc_os;
pub mod profile;
pub mod projection;
#[cfg(unix)]
pub mod ui_os;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("initialize a local profile with octoii init")]
    Uninitialized,
}
