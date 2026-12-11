//! Monotonic process/session access ceiling (`ReadOnly < Auto < Full`).

use serde::{Deserialize, Serialize};

/// Monotonic access ceiling for filesystem mounts and capability attenuation.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    ReadOnly,
    Ask,
    #[default]
    Auto,
    Full,
}
