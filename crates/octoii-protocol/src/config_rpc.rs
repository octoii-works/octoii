//! Read-only configuration snapshots and authenticated publication events.

use std::fmt;

use octoii_core::WorkspaceId;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ConfigRequest {
    Get {
        workspace: Option<WorkspaceId>,
    },
    Check {
        workspace: Option<WorkspaceId>,
    },
    Reload {
        workspace: Option<WorkspaceId>,
    },
    ApproveWorkspace {
        workspace: WorkspaceId,
        digest: [u8; 32],
    },
}

impl ConfigRequest {
    pub fn workspace(self) -> Option<WorkspaceId> {
        match self {
            Self::Get { workspace } | Self::Check { workspace } | Self::Reload { workspace } => {
                workspace
            }
            Self::ApproveWorkspace { workspace, .. } => Some(workspace),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    pub workspace: Option<WorkspaceId>,
    pub digest: [u8; 32],
    pub effective_json: String,
    pub pending: Option<WorkspaceConfigReview>,
}

impl ConfigSnapshot {
    pub fn is_for(&self, workspace: Option<WorkspaceId>) -> bool {
        self.workspace == workspace
            && self.pending.as_ref().is_none_or(|review| {
                Some(review.workspace) == workspace && review.digest == self.digest
            })
    }
}

impl fmt::Debug for ConfigSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigSnapshot")
            .field("workspace", &self.workspace)
            .field("digest", &self.digest)
            .field("pending", &self.pending)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceConfigReview {
    pub workspace: WorkspaceId,
    pub digest: [u8; 32],
    pub candidate_json: String,
}

impl fmt::Debug for WorkspaceConfigReview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceConfigReview")
            .field("workspace", &self.workspace)
            .field("digest", &self.digest)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConfigDiagnostic {
    pub message: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ConfigEvent {
    Snapshot(ConfigSnapshot),
    Diagnostic {
        workspace: Option<WorkspaceId>,
        diagnostic: ConfigDiagnostic,
    },
}

impl ConfigEvent {
    pub fn is_for(&self, workspace: Option<WorkspaceId>) -> bool {
        match self {
            Self::Snapshot(snapshot) => snapshot.is_for(workspace),
            Self::Diagnostic {
                workspace: scope, ..
            } => *scope == workspace,
        }
    }
}
