//! Host identity, model connections and time for the embeddable Proc runtime.
mod builtin_model;
mod clock;
#[cfg(unix)]
mod hub_transport;
#[cfg(unix)]
mod mobile_approval;
mod profile;

pub use builtin_model::BuiltinModel;
pub use clock::HostClock;
#[cfg(unix)]
pub use hub_transport::HttpsHub;
#[cfg(unix)]
pub use mobile_approval::{MobileApprovalReview, MobileApprover};
#[cfg(unix)]
pub use profile::{ExecPeerGrant, ExecPeerGrants, ExecReplicaGrant, VerifiedExecPeer};
pub use profile::{LocalProfile, ProcVolumeCredentials};

pub type Error = std::io::Error;
pub type Result<T> = std::io::Result<T>;
