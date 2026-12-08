//! Peer operations use the same authenticated syscall channel as the resident.

use serde::{Deserialize, Serialize};

use octoii_core::{AccessMode, HostId, HostProfile, ProcHost, WorkspaceId};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PeerRequest {
    List,
    Status { host: Option<ProcHost> },
    Change(PeerChange),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerScope {
    pub workspaces: Vec<WorkspaceId>,
    pub ceiling: AccessMode,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PeerChange {
    Invite {
        scope: PeerScope,
    },
    Join {
        token: String,
        sas: Option<String>,
        scope: PeerScope,
    },
    Grant {
        host: ProcHost,
        workspace: WorkspaceId,
        ceiling: AccessMode,
    },
    Route {
        host: ProcHost,
        contact: Vec<u8>,
    },
    Upgrade {
        host: Option<ProcHost>,
    },
    Revoke {
        host: ProcHost,
    },
    Bootstrap {
        target: String,
        manual_unlock: bool,
        name: Option<String>,
        ceiling: Option<AccessMode>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PeerReply {
    Hosts(Vec<HostProfile>),
    Exchange {
        step: PeerStep,
        peer: Option<HostId>,
        token: Option<String>,
        sas: Option<String>,
    },
    Upgraded(Vec<PeerUpgradeResult>),
    Ack,
    Revoked(RosterRevocationReport),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RosterRevocationReport {
    pub rotated: u32,
    pub pending: u32,
    pub local_only: u32,
    pub foreign: u32,
    pub envelopes_pending: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerUpgradeResult {
    pub host: HostId,
    pub version: [u32; 3],
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerStep {
    ShareInvite,
    ShareResponse,
    ShareChallenge,
    ConfirmChallenge,
    ShareConfirmation,
    ConfirmPeer,
    ShareReceipt,
    Enrolled,
}
