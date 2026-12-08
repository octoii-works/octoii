//! Agent-OS client protocol and scoped read projections.
#[cfg(unix)]
pub mod client;
#[cfg(unix)]
pub mod daemon_launch;
pub mod projection;
mod records;
#[cfg(all(unix, feature = "native-read"))]
pub mod scoped_reader;
pub mod transport;
