//! RFC-0002 §1.2: `Session` lifecycle (`Active | Archived | Deleted`),
//! `home_node`, `FsScope`, and optimistic CAS (`expected_rev`).

use serde::{Deserialize, Serialize};

use crate::{NodeId, SessionId};

use super::error::KernelError;
use super::fs_scope::FsScope;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Active,
    Archived,
    Deleted,
}

/// Persistent context container bound to one authoritative `home_node` and multi-mount `FsScope`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub home_node: NodeId,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub status: SessionStatus,
    pub fs_scope: FsScope,
    /// Monotonically increasing revision for optimistic CAS updates (never wall-clock based).
    pub rev: u64,
    /// Opaque extension metadata (e.g. `Tab/SplitTree` logical layout JSON/CBOR).
    #[serde(with = "serde_bytes")]
    pub metadata: Vec<u8>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

impl Session {
    pub fn open(id: SessionId, home_node: NodeId, fs_scope: FsScope, now_ms: u64) -> Self {
        Self {
            id,
            home_node,
            title: String::new(),
            tags: Vec::new(),
            status: SessionStatus::Active,
            fs_scope,
            rev: 1,
            metadata: Vec::new(),
            created_ms: now_ms,
            updated_ms: now_ms,
        }
    }

    pub fn with_title_and_tags(mut self, title: impl Into<String>, tags: Vec<String>) -> Self {
        self.title = title.into();
        self.tags = tags;
        self
    }

    /// Optimistic CAS update of opaque Ring 3 metadata (e.g. logical layout).
    pub fn update_metadata(
        &mut self,
        expected_rev: u64,
        metadata: Vec<u8>,
        now_ms: u64,
    ) -> Result<u64, KernelError> {
        self.ensure_not_deleted()?;
        if self.rev != expected_rev {
            return Err(KernelError::erev_conflict(format!(
                "session metadata CAS mismatch: expected rev {expected_rev}, actual {}",
                self.rev
            )));
        }
        self.metadata = metadata;
        self.rev += 1;
        self.updated_ms = now_ms;
        Ok(self.rev)
    }

    /// Optimistic CAS update of the Session's `FsScope`.
    pub fn update_fs_scope(
        &mut self,
        expected_rev: u64,
        fs_scope: FsScope,
        now_ms: u64,
    ) -> Result<u64, KernelError> {
        self.ensure_not_deleted()?;
        if self.rev != expected_rev {
            return Err(KernelError::erev_conflict(format!(
                "session FsScope CAS mismatch: expected rev {expected_rev}, actual {}",
                self.rev
            )));
        }
        self.fs_scope = fs_scope;
        self.rev += 1;
        self.updated_ms = now_ms;
        Ok(self.rev)
    }

    pub fn archive(&mut self, now_ms: u64) -> Result<(), KernelError> {
        self.ensure_not_deleted()?;
        if self.status != SessionStatus::Archived {
            self.status = SessionStatus::Archived;
            self.rev += 1;
            self.updated_ms = now_ms;
        }
        Ok(())
    }

    pub fn reopen(&mut self, now_ms: u64) -> Result<(), KernelError> {
        self.ensure_not_deleted()?;
        if self.status != SessionStatus::Active {
            self.status = SessionStatus::Active;
            self.rev += 1;
            self.updated_ms = now_ms;
        }
        Ok(())
    }

    /// Irreversibly transitions the session to `Deleted` (tombstone).
    pub fn delete(&mut self, now_ms: u64) -> Result<(), KernelError> {
        if self.status != SessionStatus::Deleted {
            self.status = SessionStatus::Deleted;
            self.rev += 1;
            self.updated_ms = now_ms;
        }
        Ok(())
    }

    fn ensure_not_deleted(&self) -> Result<(), KernelError> {
        if self.status == SessionStatus::Deleted {
            return Err(KernelError::enoent("session has been permanently deleted"));
        }
        Ok(())
    }
}
