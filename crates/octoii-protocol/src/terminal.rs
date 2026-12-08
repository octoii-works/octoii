//! Typed terminal history on the authenticated control plane.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalHistory {
    pub lines: Vec<String>,
    pub next_before: Option<u64>,
    pub truncated: bool,
}
