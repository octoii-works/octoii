//! Agent-OS client protocol and scoped read projections.
pub mod ipc;
pub mod projection;
pub mod records;
#[cfg(unix)]
pub mod rpc;
#[cfg(unix)]
pub mod scoped_reader;
pub mod wire_storage;
