//! Agent-OS client protocol and scoped read projections.
pub mod ipc;
pub mod projection;
#[cfg(unix)]
pub mod rpc;
pub mod scene;
#[cfg(unix)]
pub mod scoped_reader;
