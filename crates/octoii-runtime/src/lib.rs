//! Host identity, model connections and time for the embeddable Proc runtime.
#[cfg(unix)]
mod approval;
mod builtin_model;
mod clock;
#[cfg(unix)]
#[doc(hidden)]
pub mod https;
#[cfg(all(unix, feature = "native-storage"))]
mod hub_transport;
pub mod lifecycle;
pub mod llm;
pub mod profile;
#[cfg(unix)]
pub use approval::{APPROVAL_REQUEST, ApprovalReview, DeviceApprover};
pub use builtin_model::{
    BUILTIN_PROVIDERS, BuiltinModel, builtin_environment_configured, builtin_model_reference,
    builtin_provider, check_builtin_provider,
};
pub use clock::HostClock;
#[cfg(all(unix, feature = "native-storage"))]
pub use hub_transport::HttpsHub;
pub use profile::{LocalProfile, ProcVolumeCredentials};

pub type Error = std::io::Error;
pub type Result<T> = std::io::Result<T>;
