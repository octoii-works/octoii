//! Workspace registrations and stable Session identities.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{HostId, SessionId, WorkspaceId};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SessionAddr {
    pub host: HostId,
    pub session: SessionId,
}

impl SessionAddr {
    pub const fn new(host: HostId, session: SessionId) -> Self {
        Self { host, session }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceRegistration {
    pub id: WorkspaceId,
    pub root: PathBuf,
    pub generation: u64,
    pub identity: WorkspaceIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: SessionId,
    pub workspace: WorkspaceId,
    pub title: String,
    pub created_ms: u64,
}
