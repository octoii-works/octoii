//! Host identity, model connections and time for the embeddable Proc runtime.
mod builtin_model;
mod clock;
mod profile;

pub use builtin_model::BuiltinModel;
pub use clock::HostClock;
pub use profile::{LocalProfile, ProcVolumeCredentials};

pub type Error = std::io::Error;
pub type Result<T> = std::io::Result<T>;
