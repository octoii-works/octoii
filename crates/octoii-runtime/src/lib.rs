//! Host identity, model connections and time for the embeddable Proc runtime.
mod builtin_model;
mod clock;
#[cfg(unix)]
mod hub_transport;
mod profile;

pub use builtin_model::BuiltinModel;
pub use clock::HostClock;
#[cfg(unix)]
pub use hub_transport::HttpsHub;
pub use profile::{LocalProfile, ProcVolumeCredentials};

pub type Error = std::io::Error;
pub type Result<T> = std::io::Result<T>;
