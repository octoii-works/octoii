//! Session lifecycle, CAS layout updates, scoped `fs.read`, and archive/delete GC.

use std::collections::BTreeSet;
use std::path::PathBuf;

use octoii_core::{
    ActorId, FsScope, KernelError, KernelEventKind, ProcInstance, QueueItemStatus, Session,
    SessionId, SessionStatus, StopSignal,
};
use octoii_layout::SessionLayout;
use octoii_protocol::FileSlice;

use crate::fs_read::read_scoped_file_slice;

use super::Microkernel;

impl Microkernel {
    pub(super) fn create_session(
        &self,
        title: String,
        fs_scope: FsScope,
        tags: Vec<String>,
        actor: ActorId,
    ) -> Result<Session, KernelError> {
        let id = SessionId(rand::random());
        let now = self.clock.now_ms();
        let mut session =
            Session::open(id, self.node.node_id(), fs_scope, now).with_title_and_tags(title, tags);
        let initial_layout = SessionLayout::new(id);
        session.metadata = initial_layout
            .to_metadata_bytes()
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        self.persistence
            .save_session(&session)
            .map_err(|e| KernelError::einternal(format!("persist session failed: {e}")))?;
        {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            guard.sessions.insert(id, session.clone());
        }
        self.runtime.events().publish(
            now,
            actor,
            Some(session.id),
            KernelEventKind::SessionUpdated {
                session_id: session.id,
                rev: session.rev,
                status: session.status,
            },
        );
        Ok(session)
    }

    pub(super) fn list_sessions(
        &self,
        allowed_sessions: Option<&BTreeSet<SessionId>>,
    ) -> Result<Vec<Session>, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        Ok(guard
            .sessions
            .values()
            .filter(|s| allowed_sessions.is_none_or(|allowed| allowed.contains(&s.id)))
            .cloned()
            .collect())
    }

    pub(super) fn get_session(&self, session_id: SessionId) -> Result<Session, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        guard
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| KernelError::enoent(format!("session {session_id} not found")))
    }

    pub(super) async fn update_session_state(
        &self,
        session_id: SessionId,
        expected_rev: u64,
        status: SessionStatus,
        actor: ActorId,
    ) -> Result<Session, KernelError> {
        let now = self.clock.now_ms();
        let (updated, procs_to_stop, artifact_gc) = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            let session = guard
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| KernelError::enoent(format!("session {session_id} not found")))?;
            if session.rev != expected_rev {
                return Err(KernelError::erev_conflict(format!(
                    "expected rev {expected_rev}, actual {}",
                    session.rev
                )));
            }
            match status {
                SessionStatus::Active => session.reopen(now)?,
                SessionStatus::Archived => session.archive(now)?,
                SessionStatus::Deleted => session.delete(now)?,
            }
            let updated = session.clone();
            let procs_to_stop: Vec<ProcInstance> =
                if matches!(status, SessionStatus::Archived | SessionStatus::Deleted) {
                    guard
                        .procs
                        .iter()
                        .filter(|(_, p)| {
                            p.view.session_id == session_id && !p.view.state.is_terminal()
                        })
                        .map(|(&inst, _)| inst)
                        .collect()
                } else {
                    Vec::new()
                };

            let artifact_gc = if status == SessionStatus::Deleted {
                for entry in &mut guard.queue {
                    if entry.session_id == session_id && entry.status == QueueItemStatus::Queued {
                        entry.status = QueueItemStatus::Cancelled;
                        let _ = self.persistence.save_queue_item(entry);
                    }
                }
                let removed_keys: Vec<(SessionId, String)> = guard
                    .artifacts
                    .range((session_id, String::new())..)
                    .take_while(|((sid, _), _)| *sid == session_id)
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut removed_hashes = Vec::with_capacity(removed_keys.len());
                for key in removed_keys {
                    guard.artifacts.remove(&key);
                    removed_hashes.push(key.1);
                }
                let still_referenced: BTreeSet<String> = guard
                    .artifacts
                    .keys()
                    .map(|(_, hash)| hash.clone())
                    .collect();
                Some((removed_hashes, still_referenced))
            } else {
                None
            };
            (updated, procs_to_stop, artifact_gc)
        };
        self.persistence
            .save_session(&updated)
            .map_err(|e| KernelError::einternal(format!("persist session failed: {e}")))?;
        if let Some((removed_hashes, still_referenced)) = artifact_gc {
            self.persistence
                .delete_session_artifacts(session_id, &removed_hashes, &still_referenced)
                .map_err(|e| KernelError::einternal(format!("gc session artifacts failed: {e}")))?;
        }
        for inst in procs_to_stop {
            let _ = self.stop_proc(inst, StopSignal::Terminate, true).await;
        }
        self.runtime.events().publish(
            now,
            actor,
            Some(updated.id),
            KernelEventKind::SessionUpdated {
                session_id: updated.id,
                rev: updated.rev,
                status: updated.status,
            },
        );
        Ok(updated)
    }

    pub(super) fn update_session_layout(
        &self,
        session_id: SessionId,
        expected_rev: u64,
        layout: SessionLayout,
        actor: ActorId,
    ) -> Result<Session, KernelError> {
        if layout.session_id != session_id {
            return Err(KernelError::eperm("layout session_id mismatch"));
        }
        let encoded = layout
            .to_metadata_bytes()
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        let now = self.clock.now_ms();
        let updated = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            let session = guard
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| KernelError::enoent(format!("session {session_id} not found")))?;
            session.update_metadata(expected_rev, encoded, now)?;
            session.clone()
        };
        self.persistence
            .save_session(&updated)
            .map_err(|e| KernelError::einternal(format!("persist session failed: {e}")))?;
        self.runtime.events().publish(
            now,
            actor,
            Some(updated.id),
            KernelEventKind::SessionUpdated {
                session_id: updated.id,
                rev: updated.rev,
                status: updated.status,
            },
        );
        Ok(updated)
    }

    pub(super) async fn fs_read_session(
        &self,
        session_id: SessionId,
        path: PathBuf,
        start_line: u32,
        max_lines: u16,
    ) -> Result<FileSlice, KernelError> {
        let fs_scope = {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            let session = guard
                .sessions
                .get(&session_id)
                .ok_or_else(|| KernelError::enoent(format!("session {session_id} not found")))?;
            session.fs_scope.clone()
        };
        tokio::task::spawn_blocking(move || {
            read_scoped_file_slice(&fs_scope, &path, start_line, max_lines)
        })
        .await
        .map_err(|e| KernelError::einternal(e.to_string()))?
    }
}
