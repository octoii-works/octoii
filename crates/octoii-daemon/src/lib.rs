//! Resident Agent-OS process and display server.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod bootstrap;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod error;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod exec;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod exec_peer;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod exec_protocol;
#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
mod harness;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod host_publication;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod hub;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod ipc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod manager;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod peer_pairing;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod release;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod rpc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod state;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use manager::drivers::run_term_holder_entry;
pub use octoii_runtime::{Error, LocalProfile, Result};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use service::Daemon;
