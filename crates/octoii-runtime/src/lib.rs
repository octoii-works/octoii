//! Host identity, model connections and time for the embeddable Proc runtime.
#[cfg(unix)]
mod approval;
mod builtin_model;
mod clock;
#[cfg(unix)]
mod daemon_launch;
#[cfg(unix)]
mod hub_transport;
pub mod lifecycle;
pub mod llm;
pub mod profile;
#[cfg(unix)]
pub use daemon_launch::ensure_daemon;

#[cfg(unix)]
pub use approval::{ApprovalReview, DeviceApprover};
pub use builtin_model::{
    BUILTIN_PROVIDERS, BuiltinModel, builtin_environment_configured, builtin_model_reference,
    builtin_provider, check_builtin_provider,
};
pub use clock::HostClock;
#[cfg(unix)]
pub use hub_transport::HttpsHub;
#[cfg(unix)]
pub use profile::{
    ExecPeerAdministrator, ExecPeerGrant, ExecPeerGrants, ExecReplicaGrant, VerifiedExecPeer,
};
pub use profile::{LocalProfile, ProcVolumeCredentials};

pub type Error = std::io::Error;
pub type Result<T> = std::io::Result<T>;
