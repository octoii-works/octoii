//! Resident Agent-OS process and display server.
#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
mod acp;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod exec_peer;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod exec_protocol;
#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
mod harness;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod ipc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod proc_os;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod service;
pub use octoii_runtime::{Error, LocalProfile, Result};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use proc_os::run_term_holder_entry;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use service::Daemon;
