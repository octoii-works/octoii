//! Always-on host services over the embeddable runtime.
#[cfg(feature = "control-plane")]
mod control_plane;
mod host;
mod ipc;
mod observer;
mod peer_sync;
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
