//! Agent-OS volume contracts and single-machine storage.
//!
//! The local and memory implementations share transactional behavior. The
//! distributed storage and crash-consistency gates use the Siphon adapter.

mod local;
mod mem;
mod octoii_store;
#[cfg(feature = "siphon-rust")]
mod siphon;

pub use local::LocalVolumeStore;
pub use mem::MemVolumeStore;
pub use octoii_store::*;
#[cfg(feature = "siphon-rust")]
pub use siphon::{
    SiphonDesktop, SiphonEmbedded, SiphonReadKeys, SiphonReadView, SiphonVolumeStore,
    VolumeSyncControl,
};
use siphon_sdk::error;
pub use siphon_sdk::error::{
    FenceState, IntegrityKind, PreconditionKind, StoreError, UnsupportedOperation,
};
pub use siphon_sdk::volume;
pub use volume::*;

#[cfg(unix)]
pub mod native {
    pub use siphon_sdk::{
        Engine, NativeReadSnapshot, NativeSiphon, NativeVolumeStore, VolumeReadAccess,
    };
}
