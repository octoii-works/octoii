//! Minimal Ring 0 terminal dimensions, attachment identity, and key input primitives.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct TerminalAttachmentId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalRole {
    Observer,
    Controller,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

impl Default for PtySize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

impl PtySize {
    pub fn is_valid(self) -> bool {
        (1..=1000).contains(&self.cols)
            && (1..=1000).contains(&self.rows)
            && usize::from(self.cols) * usize::from(self.rows) <= 262_144
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TerminalKey {
    Bytes(#[serde(with = "serde_bytes")] Vec<u8>),
    Enter,
    Escape,
    Backspace,
}
