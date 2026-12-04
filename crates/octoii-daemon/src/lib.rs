//! Always-on host services over the embeddable runtime.
#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
pub mod acp;
mod approval_presence;
#[cfg(feature = "control-plane")]
mod control_plane;
#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
mod harness;
mod host;
mod ipc;
mod observer;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod proc_os;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use proc_os::run_term_holder_entry;
mod remote_exec;
mod sandbox;
mod service;
mod tunnel;
mod webhook;
mod workspace_executor;
#[cfg(feature = "control-plane")]
pub use control_plane::ControlPlaneService;
pub use host::HostExecution;
pub use octoii_runtime::{Error, LocalProfile, Result};
pub use service::Daemon;
pub use tunnel::TunnelServeConfig;
pub use webhook::{WebhookInbox, WebhookService};
#[cfg(unix)]
mod codemode;
