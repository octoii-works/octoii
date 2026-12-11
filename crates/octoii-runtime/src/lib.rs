//! Node identity, profile directory management, credential persistence, and host clock.

#![forbid(unsafe_code)]

pub mod clock;
pub mod profile;

pub use clock::HostClock;
pub use profile::{CredentialStore, FileCredentialStore, MemoryCredentialStore, NodeProfile};
