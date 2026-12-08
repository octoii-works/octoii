//! Agent-OS client protocol and scoped read projections.
#[cfg(unix)]
pub mod client;
#[cfg(unix)]
pub mod daemon_launch;
pub mod projection;
#[cfg(unix)]
pub mod scoped_reader;
