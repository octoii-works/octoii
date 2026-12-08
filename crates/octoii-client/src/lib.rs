//! Agent-OS client protocol and scoped read projections.
pub mod browser;
pub mod ipc;
pub mod projection;
pub mod records;
#[cfg(unix)]
pub mod rpc;
pub mod scene;
#[cfg(unix)]
pub mod scoped_reader;
