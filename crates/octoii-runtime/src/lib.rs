//! Local node identity, directory management, credential persistence, and wall clock.

#![forbid(unsafe_code)]

pub mod clock;
pub mod node;

pub use clock::Clock;
pub use node::{CredentialStore, FileCredentialStore, LocalNode, MemoryCredentialStore};
