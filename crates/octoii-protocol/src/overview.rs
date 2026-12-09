//! Authenticated, normalized overview of the resident's catalog and processes.

use octoii_core::{
    HostId, HostProfile, ProcRecord, SessionRecord, WorkspaceId, WorkspaceRegistration,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OverviewEvent {
    Snapshot(OverviewSnapshot),
    WorkspaceUpdated(WorkspaceRegistration),
    WorkspaceRemoved(WorkspaceId),
    SessionUpdated(SessionRecord),
    ProcUpdated(Box<ProcRecord>),
    HostUpdated(HostProfile),
    ResyncRequired,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OverviewSnapshot {
    pub local_host: HostId,
    pub hosts: Vec<HostProfile>,
    pub workspaces: Vec<WorkspaceRegistration>,
    pub sessions: Vec<SessionRecord>,
    pub procs: Vec<ProcRecord>,
}
