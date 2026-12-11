//! BLAKE3 content-addressed binary artifacts (`artifact.put / get / stat / list`).

use octoii_core::{
    ActorId, ArtifactBlob, ArtifactMeta, KernelError, KernelEventKind, MAX_ARTIFACT_BYTES,
    MAX_SESSION_ARTIFACT_BYTES, SessionId, SessionStatus, validate_artifact_hash,
};

use super::{Microkernel, record_idem};

impl Microkernel {
    pub(super) fn put_artifact(
        &self,
        session_id: SessionId,
        actor: ActorId,
        mime: String,
        name: Option<String>,
        bytes: Vec<u8>,
        idempotency_key: Option<String>,
    ) -> Result<ArtifactMeta, KernelError> {
        let now = self.clock.now_ms();
        let idem_key = idempotency_key.map(|key| format!("{session_id}:{key}"));
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        if let Some(key) = idem_key.as_deref()
            && let Some(cached) = guard.artifact_put_idem.get(key)
        {
            return Ok(cached.clone());
        }
        let session = guard
            .sessions
            .get(&session_id)
            .ok_or_else(|| KernelError::enoent(format!("session {session_id} not found")))?;
        if session.status == SessionStatus::Deleted {
            return Err(KernelError::eperm(
                "cannot store artifact inside deleted session",
            ));
        }
        if bytes.len() > MAX_ARTIFACT_BYTES {
            return Err(KernelError::enospc(format!(
                "artifact size {} exceeds MAX_ARTIFACT_BYTES ({MAX_ARTIFACT_BYTES})",
                bytes.len()
            )));
        }

        let hash_hex = blake3::hash(&bytes).to_hex().to_string();
        if let Some(existing) = guard
            .artifacts
            .get(&(session_id, hash_hex.clone()))
            .cloned()
        {
            if let Some(key) = idem_key {
                record_idem(&mut guard.artifact_put_idem, key, existing.clone());
            }
            return Ok(existing);
        }

        let size_bytes = u64::try_from(bytes.len())
            .map_err(|_| KernelError::enospc("artifact size overflows u64"))?;
        let used_bytes = guard
            .artifacts
            .range((session_id, String::new())..)
            .take_while(|((sid, _), _)| *sid == session_id)
            .map(|(_, meta)| meta.size_bytes)
            .fold(0u64, u64::saturating_add);
        if used_bytes.saturating_add(size_bytes) > MAX_SESSION_ARTIFACT_BYTES {
            return Err(KernelError::enospc(format!(
                "session {session_id} artifact quota exceeded ({used_bytes} + {size_bytes} > {MAX_SESSION_ARTIFACT_BYTES})"
            )));
        }

        let meta = ArtifactMeta {
            hash_hex: hash_hex.clone(),
            session_id,
            size_bytes,
            mime: mime.clone(),
            name,
            created_ms: now,
        };
        self.persistence
            .save_artifact(&meta, &bytes)
            .map_err(|e| KernelError::einternal(format!("persist artifact failed: {e}")))?;
        if let Some(key) = idem_key {
            record_idem(&mut guard.artifact_put_idem, key, meta.clone());
        }
        guard
            .artifacts
            .insert((session_id, hash_hex.clone()), meta.clone());
        drop(guard);

        self.runtime.events().publish(
            now,
            actor,
            Some(session_id),
            KernelEventKind::ArtifactStored {
                session_id,
                hash_hex,
                size_bytes,
                mime,
            },
        );
        Ok(meta)
    }

    pub(super) async fn get_artifact(
        &self,
        session_id: SessionId,
        hash_hex: &str,
    ) -> Result<ArtifactBlob, KernelError> {
        validate_artifact_hash(hash_hex)?;
        let meta = self.stat_artifact(session_id, hash_hex)?;
        let persistence = self.persistence.clone();
        let expected_hash = meta.hash_hex.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let bytes = persistence
                .read_artifact_bytes(&expected_hash)
                .map_err(|e| KernelError::einternal(format!("read artifact failed: {e}")))?;
            let actual_hash = blake3::hash(&bytes).to_hex().to_string();
            if actual_hash != expected_hash {
                return Err(KernelError::einternal(format!(
                    "artifact integrity mismatch: expected {expected_hash}, got {actual_hash}"
                )));
            }
            Ok(bytes)
        })
        .await
        .map_err(|e| KernelError::einternal(e.to_string()))??;
        Ok(ArtifactBlob { meta, bytes })
    }

    pub(super) fn stat_artifact(
        &self,
        session_id: SessionId,
        hash_hex: &str,
    ) -> Result<ArtifactMeta, KernelError> {
        validate_artifact_hash(hash_hex)?;
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        guard
            .artifacts
            .get(&(session_id, hash_hex.to_string()))
            .cloned()
            .ok_or_else(|| KernelError::enoent(format!("artifact {hash_hex} not found")))
    }

    pub(super) fn list_artifacts(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<ArtifactMeta>, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        Ok(guard
            .artifacts
            .range((session_id, String::new())..)
            .take_while(|((sid, _), _)| *sid == session_id)
            .map(|(_, meta)| meta.clone())
            .collect())
    }
}
