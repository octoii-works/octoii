//! Octoii Durable adapters over the Siphon scope and lease engine.
#![forbid(unsafe_code)]

mod auth;
mod effects;
mod locator;
mod store;

pub use auth::{CapabilityBridge, CapabilityError, CapabilityPolicy};
#[cfg(target_arch = "wasm32")]
pub use effects::LocalEffectRunner;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use effects::SiphonEffectRunner;
pub use effects::{project_effect_outcome, restore_effect_outcome};
pub use locator::{SiphonObjectLocator, scope_id};
pub use store::{ObjectStoreConfig, SiphonObjectStore, started_effect_epoch, wait_for_events};
