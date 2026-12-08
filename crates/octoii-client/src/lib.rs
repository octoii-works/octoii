//! Agent-OS client protocol and scoped read projections.
#[cfg(unix)]
pub mod client;
#[cfg(unix)]
pub mod daemon_launch;
pub mod projection;
pub mod records;
#[cfg(unix)]
pub mod scoped_reader;
pub mod transport;
pub mod wire_storage;
