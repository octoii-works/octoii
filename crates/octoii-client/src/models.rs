use octoii_core::{agent::ThreadEvent, permissions::Mode};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub context_length: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewThread {
    pub title: String,
    pub model: String,
    pub mode: Mode,
    pub workspace: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub enum TurnOutcome {
    Queued,
    Complete(Vec<(u64, ThreadEvent)>),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerTunnelConfig {
    pub relays: Vec<String>,
    pub direct_addrs: Vec<SocketAddr>,
}
