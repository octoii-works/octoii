//! Fenced and approved remote execution over authenticated host transports.
//!
//! The host supplies the authenticated scope and lease epoch, and restores its
//! durable journal before accepting requests. The server records the exact
//! launch reservation before dispatch. A replay reconciles the existing effect
//! and verifies the process identity before attempting recovery.
//!
//! The `local` feature supplies an OS sandbox adapter for Linux and macOS.

pub mod approval;
pub mod client;
pub mod frame;
#[cfg(all(feature = "local", any(target_os = "linux", target_os = "macos")))]
pub mod local;
pub mod managed;
pub mod output;

#[cfg(all(test, feature = "local", any(target_os = "linux", target_os = "macos")))]
mod socket_golden;
