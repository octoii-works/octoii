//! Agent-OS volume contracts and single-machine storage.
//!
//! The local and memory implementations share transactional behavior. The
//! distributed storage and crash-consistency gates use the Siphon adapter.

mod error;
mod local;
mod mem;
mod octoii_store;
mod siphon;
pub mod volume;

pub use error::{FenceState, IntegrityKind, PreconditionKind, StoreError, UnsupportedOperation};
pub use local::LocalVolumeStore;
pub use mem::MemVolumeStore;
pub use octoii_store::*;
pub use siphon::{
    SiphonDesktop, SiphonEmbedded, SiphonReadKeys, SiphonReadView, SiphonVolumeStore,
    VolumeSyncControl,
};
pub use volume::*;
