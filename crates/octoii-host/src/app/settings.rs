//! Authenticated settings and Synced Home operations for native hosts.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as SyncMutex, Weak},
};

use futures_util::StreamExt;
use octoii_core::{Preferences, WorkspaceId};
use octoii_protocol::{
    config_rpc::{ConfigEvent, WorkspaceConfigReview},
    peer::{PeerChange, PeerReply},
    settings::{OperatorReview, PreferenceChange, SettingsReply, SettingsRequest, SettingsStatus},
    synced_home::{SyncedHomeEntry, SyncedHomeFile, SyncedHomeReply, SyncedHomeRequest},
};
use tokio::sync::{Mutex, watch};

use crate::{HostError, Result, runtime::AbortOnDrop};

use super::{AppBackend, Retry, pooled};

#[derive(Clone, Default)]
pub struct SettingsSnapshot {
    pub status: Option<SettingsStatus>,
    pub preferences: Option<Preferences>,
    pub peer_review: Option<OperatorReview>,
}

pub struct SettingsStore {
    backend: Arc<dyn AppBackend>,
    state: watch::Sender<SettingsSnapshot>,
    peer_operations: Mutex<()>,
    preference_operations: Mutex<()>,
    workspaces: SyncMutex<BTreeMap<WorkspaceId, Weak<WorkspaceReviewWatch>>>,
}

impl SettingsStore {
    pub(super) fn new(backend: Arc<dyn AppBackend>) -> Self {
        Self {
            backend,
            state: watch::channel(SettingsSnapshot::default()).0,
            peer_operations: Mutex::new(()),
            preference_operations: Mutex::new(()),
            workspaces: SyncMutex::default(),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<SettingsSnapshot> {
        self.state.subscribe()
    }

    pub(super) fn workspace_review(&self, workspace: WorkspaceId) -> Arc<WorkspaceReviewWatch> {
        pooled(&self.workspaces, workspace, || {
            let (publish, state) = watch::channel(None);
            let backend = self.backend.clone();
            let task = tokio::spawn(async move {
                let mut retry = Retry::default();
                loop {
                    if let Ok(mut stream) = backend.observe_config(Some(workspace)).await {
                        while let Some(Ok(event)) = stream.next().await {
                            if !event.is_for(Some(workspace)) {
                                break;
                            }
                            if let ConfigEvent::Snapshot(snapshot) = event {
                                retry.reset();
                                publish.send_replace(snapshot.pending);
                            }
                        }
                    }
                    publish.send_replace(None);
                    retry.wait().await;
                }
            });
            WorkspaceReviewWatch {
                state,
                _task: AbortOnDrop(task.abort_handle()),
            }
        })
    }

    pub fn requires_biometrics(&self) -> bool {
        self.state
            .borrow()
            .preferences
            .as_ref()
            .is_none_or(|prefs| prefs.security.require_biometrics)
    }

    pub async fn status(&self) -> Result<SettingsStatus> {
        let SettingsReply::Status(status) = self
            .backend
            .settings_request(SettingsRequest::Status)
            .await?
        else {
            return Err(HostError::InvalidReply);
        };
        self.state
            .send_modify(|state| state.status = Some(status.clone()));
        Ok(status)
    }

    pub async fn preferences(&self) -> Result<Preferences> {
        let _guard = self.preference_operations.lock().await;
        let preferences = self.backend.preferences().await?;
        self.state
            .send_modify(|state| state.preferences = Some(preferences.clone()));
        Ok(preferences)
    }

    pub async fn set_preference(&self, change: PreferenceChange) -> Result<Preferences> {
        let _guard = self.preference_operations.lock().await;
        let SettingsReply::Preferences(preferences) = self
            .backend
            .settings_request(SettingsRequest::SetPreference(change))
            .await?
        else {
            return Err(HostError::InvalidReply);
        };
        self.state
            .send_modify(|state| state.preferences = Some(preferences.clone()));
        Ok(preferences)
    }

    pub async fn review_peer(&self, change: PeerChange) -> Result<OperatorReview> {
        let _guard = self.peer_operations.lock().await;
        let SettingsReply::Review(review) = self
            .backend
            .settings_request(SettingsRequest::ReviewPeer(change))
            .await?
        else {
            return Err(HostError::InvalidReply);
        };
        self.state
            .send_modify(|state| state.peer_review = Some(review.clone()));
        Ok(review)
    }

    pub async fn decide_peer(&self, review: &OperatorReview, approved: bool) -> Result<PeerReply> {
        let _guard = self.peer_operations.lock().await;
        if self.state.borrow().peer_review.as_ref() != Some(review) {
            return Err(HostError::InvalidReply);
        }
        let SettingsReply::Peer { reply, .. } = self
            .backend
            .settings_request(SettingsRequest::DecidePeer {
                id: review.id,
                digest: review.digest,
                approved,
            })
            .await?
        else {
            return Err(HostError::InvalidReply);
        };
        self.state.send_modify(|state| state.peer_review = None);
        Ok(reply)
    }

    pub async fn request(&self, request: SettingsRequest) -> Result<SettingsReply> {
        self.backend.settings_request(request).await
    }

    pub async fn list_files(&self, prefix: Option<String>) -> Result<Vec<SyncedHomeEntry>> {
        match self
            .backend
            .synced_home(SyncedHomeRequest::List { prefix })
            .await?
        {
            SyncedHomeReply::Entries(entries) => Ok(entries),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn read_file(&self, path: String) -> Result<SyncedHomeFile> {
        match self
            .backend
            .synced_home(SyncedHomeRequest::Read { path: path.clone() })
            .await?
        {
            SyncedHomeReply::File(file) if file.entry.path == path => Ok(file),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn write_file(
        &self,
        path: String,
        content: String,
        expected_rev: Option<u64>,
    ) -> Result<SyncedHomeEntry> {
        match self
            .backend
            .synced_home(SyncedHomeRequest::Write {
                path: path.clone(),
                content,
                expected_rev,
            })
            .await?
        {
            SyncedHomeReply::Written(entry) if entry.path == path => Ok(entry),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn delete_file(&self, path: String, expected_rev: u64) -> Result<()> {
        match self
            .backend
            .synced_home(SyncedHomeRequest::Delete { path, expected_rev })
            .await?
        {
            SyncedHomeReply::Deleted => Ok(()),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn memory_budget(&self) -> Result<MemoryBudget> {
        let index = self.read_file("memory/MEMORY.md".into()).await?;
        Ok(MemoryBudget::for_text(&index.content))
    }
}

pub(super) struct WorkspaceReviewWatch {
    pub(super) state: watch::Receiver<Option<WorkspaceConfigReview>>,
    _task: AbortOnDrop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryBudget {
    pub lines: usize,
    pub bytes: usize,
    pub line_limit: usize,
    pub byte_limit: usize,
}

impl MemoryBudget {
    pub fn for_text(text: &str) -> Self {
        Self {
            lines: text.lines().count(),
            bytes: text.len(),
            line_limit: 150,
            byte_limit: 8 * 1024,
        }
    }
}
