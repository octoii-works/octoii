use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use super::{DaemonWriter, OctoiiStore, Volume, invalid_operation};
use crate::codec::{RecordFamily, RecordSchema, VersionedRecord, families};
use crate::keys::{
    DRIVER_ASSISTANT_STATE_KEY, DRIVER_CHECKPOINT_PREFIX, DRIVER_STATE_PREFIX, StoreKey,
};
use crate::{
    BlobAttach, BlobRef, Cursor, LeaseGuard, ReadView, ScanOrder, StoreError, VolumeReader,
    VolumeWriter, WriteOp,
};

const DRIVER_STATE: RecordSchema<DriverState> = RecordSchema::for_family(families::DRIVER_STATE);
const PAGE: usize = 128;

#[derive(Serialize, Deserialize)]
struct StateRow {
    value: Bytes,
    blobs: Vec<BlobRef>,
}

type DriverState = BTreeMap<Bytes, StateRow>;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentContext {
    pub instructions: String,
    pub startup_context: String,
}

impl VersionedRecord for AgentContext {
    const FAMILY: RecordFamily = families::AGENT_CONTEXT;
}

impl AgentContext {
    pub fn prompt(&self) -> String {
        [self.instructions.as_str(), self.startup_context.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

impl<S: VolumeReader + VolumeWriter> OctoiiStore<S, DaemonWriter> {
    /// Capture Builtin's private state and retain its attachment edges in one CAS.
    pub async fn checkpoint_builtin(
        &self,
        session: [u8; 16],
        proc: [u8; 16],
        turn: u64,
        lease: &LeaseGuard,
    ) -> Result<Cursor, StoreError> {
        let volume = Volume::Session(session);
        let view = self.open_view(volume).await?;
        let state = read_state(&view, proc).await?;
        self.commit(
            volume,
            lease,
            Some(view.cursor()),
            checkpoint_ops(proc, turn, &state)?,
        )
        .await
    }

    /// Load the most recent completed answer from this Proc's rewindable state.
    pub async fn builtin_context(
        &self,
        session: [u8; 16],
        proc: [u8; 16],
    ) -> Result<Option<Bytes>, StoreError> {
        let view = self.open_view(Volume::Session(session)).await?;
        view.get(&driver_key(proc, DRIVER_ASSISTANT_STATE_KEY))
            .await
    }

    /// Read Builtin context at the most recent checkpoint at or before the anchor.
    pub async fn builtin_context_at(
        &self,
        session: [u8; 16],
        proc: [u8; 16],
        anchor: u64,
    ) -> Result<Option<Bytes>, StoreError> {
        let view = self.open_view(Volume::Session(session)).await?;
        let prefix = driver_key(proc, DRIVER_CHECKPOINT_PREFIX);
        let after = anchor.checked_add(1).map(|next| checkpoint_key(proc, next));
        let page = view
            .scan_prefix(&prefix, ScanOrder::Desc, after.as_deref(), 1)
            .await?;
        if let Some(blob) = page.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob });
        }
        let Some((key, bytes)) = page.entries.first() else {
            return Ok(None);
        };
        if !key.starts_with(&prefix)
            || key.len() != prefix.len() + 8
            || key > &checkpoint_key(proc, anchor)
        {
            return Err(invalid_operation(
                "Builtin checkpoint is outside its anchor",
            ));
        }
        Ok(decode_checkpoint(bytes)?
            .remove(&DRIVER_ASSISTANT_STATE_KEY[DRIVER_STATE_PREFIX.len()..])
            .map(|row| row.value))
    }

    /// Include the new answer and its checkpoint in the transaction that records completion.
    pub async fn builtin_completion_ops(
        &self,
        view: &impl ReadView,
        proc: [u8; 16],
        turn: u64,
        answer: Bytes,
    ) -> Result<Vec<WriteOp>, StoreError> {
        let mut state = read_state(view, proc).await?;
        state.insert(
            Bytes::from_static(&DRIVER_ASSISTANT_STATE_KEY[DRIVER_STATE_PREFIX.len()..]),
            StateRow {
                value: answer.clone(),
                blobs: Vec::new(),
            },
        );
        let mut ops = checkpoint_ops(proc, turn, &state)?;
        ops.push(WriteOp::Put {
            key: driver_key(proc, DRIVER_ASSISTANT_STATE_KEY),
            value: answer,
            blobs: Vec::new(),
        });
        Ok(ops)
    }

    /// Reconstruct only this Proc's driver state in a new fenced commit.
    /// Driver admission, archives, receipts and sibling rows stay outside this write set.
    pub async fn rewind_builtin(
        &self,
        session: [u8; 16],
        proc: [u8; 16],
        turn: u64,
        lease: &LeaseGuard,
    ) -> Result<Cursor, StoreError> {
        let volume = Volume::Session(session);
        let view = self.open_view(volume).await?;
        let checkpoint = view
            .get(&checkpoint_key(proc, turn))
            .await?
            .ok_or_else(|| invalid_operation("Builtin checkpoint does not exist"))?;
        let state = decode_checkpoint(&checkpoint)?;
        let prefix = driver_key(proc, DRIVER_STATE_PREFIX);
        let mut writes = Vec::new();
        for (key, _) in scan_state(&view, &prefix).await? {
            if !state.contains_key(&key[prefix.len()..]) {
                writes.push(WriteOp::Delete { key });
            }
        }
        for (suffix, row) in state {
            let key = [prefix.as_ref(), suffix.as_ref()].concat().into();
            let blobs = row.blobs.into_iter().map(BlobAttach::Existing).collect();
            writes.push(WriteOp::Put {
                key,
                value: row.value,
                blobs,
            });
        }
        self.commit(volume, lease, Some(view.cursor()), writes)
            .await
    }
}

fn decode_checkpoint(bytes: &[u8]) -> Result<DriverState, StoreError> {
    let state = DRIVER_STATE.decode(bytes)?;
    if state.keys().any(Bytes::is_empty) {
        return Err(invalid_operation("invalid Builtin checkpoint rows"));
    }
    Ok(state)
}

async fn read_state(view: &impl ReadView, proc: [u8; 16]) -> Result<DriverState, StoreError> {
    let prefix = driver_key(proc, DRIVER_STATE_PREFIX);
    let mut state = DriverState::new();
    for (key, value) in scan_state(view, &prefix).await? {
        let blobs = view.row_blobs(&key).await?;
        state.insert(key.slice(prefix.len()..), StateRow { value, blobs });
    }
    Ok(state)
}

fn checkpoint_ops(
    proc: [u8; 16],
    turn: u64,
    state: &DriverState,
) -> Result<Vec<WriteOp>, StoreError> {
    let blobs = state
        .values()
        .flat_map(|row| row.blobs.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(BlobAttach::Existing)
        .collect();
    let key = checkpoint_key(proc, turn);
    let value = DRIVER_STATE.encode(state)?;
    Ok(vec![
        WriteOp::ExpectAbsent { key: key.clone() },
        WriteOp::Put {
            key,
            value: value.into(),
            blobs,
        },
    ])
}

fn driver_key(proc: [u8; 16], key: &[u8]) -> Bytes {
    StoreKey::Driver { proc, key }.encode()
}

fn checkpoint_key(proc: [u8; 16], turn: u64) -> Bytes {
    driver_key(
        proc,
        &[DRIVER_CHECKPOINT_PREFIX, &turn.to_be_bytes()].concat(),
    )
}

async fn scan_state(
    view: &impl ReadView,
    prefix: &[u8],
) -> Result<Vec<(Bytes, Bytes)>, StoreError> {
    let mut rows = Vec::new();
    let mut cursor = None;
    loop {
        let page = view
            .scan_prefix(prefix, ScanOrder::Asc, cursor.as_deref(), PAGE)
            .await?;
        if let Some(blob) = page.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob });
        }
        if page
            .entries
            .iter()
            .any(|(key, _)| key.len() <= prefix.len() || !key.starts_with(prefix))
        {
            return Err(invalid_operation("invalid Builtin state key"));
        }
        rows.extend(page.entries);
        let Some(next) = page.next_cursor else {
            return Ok(rows);
        };
        if cursor.as_ref().is_some_and(|previous| previous >= &next) {
            return Err(invalid_operation("invalid Builtin state cursor"));
        }
        cursor = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HlcTimestamp, HostId, MemVolumeStore, VolumeAdmin};

    #[tokio::test]
    async fn rewind_restores_blob_edges_and_preserves_sibling_artifacts_and_receipts() {
        let authority = HostId([51; 32]);
        let backend = MemVolumeStore::new(authority, || HlcTimestamp {
            physical_ms: 100,
            ..HlcTimestamp::default()
        });
        let store = OctoiiStore::daemon_writer(backend, authority);
        let session = [52; 16];
        let first = [53; 16];
        let sibling = [54; 16];
        let volume = Volume::Session(session);
        store.open_volume(volume).await.unwrap();
        let lease = store.acquire_lease(volume, 30_000).await.unwrap();
        let state = driver_key(first, b"state/context");
        let answer = driver_key(first, DRIVER_ASSISTANT_STATE_KEY);
        let fresh = driver_key(first, b"state/temporary");
        let sibling_state = driver_key(sibling, b"state/context");
        let artifact = StoreKey::Artifact(b"sibling").encode();
        let decision = StoreKey::ApprovalDecision(b"sibling").encode();
        let dispatch = StoreKey::Dispatch([55; 16]).encode();
        let attachment = store
            .stage_blob(volume, Bytes::from_static(b"original context"))
            .await
            .unwrap();
        let reference = attachment.blob_ref().clone();
        store
            .commit(
                volume,
                &lease,
                None,
                vec![
                    WriteOp::Put {
                        key: state.clone(),
                        value: Bytes::from_static(b"old"),
                        blobs: vec![BlobAttach::Staged(attachment)],
                    },
                    WriteOp::Put {
                        key: answer.clone(),
                        value: Bytes::from_static(b"earlier"),
                        blobs: Vec::new(),
                    },
                ],
            )
            .await
            .unwrap();
        store
            .checkpoint_builtin(session, first, 1, &lease)
            .await
            .unwrap();
        let put = |key| WriteOp::Put {
            key,
            value: Bytes::from_static(b"new"),
            blobs: Vec::new(),
        };
        store
            .commit(
                volume,
                &lease,
                None,
                vec![
                    put(state.clone()),
                    put(answer),
                    put(fresh.clone()),
                    put(sibling_state.clone()),
                    put(artifact.clone()),
                    put(decision.clone()),
                    put(dispatch.clone()),
                ],
            )
            .await
            .unwrap();
        store
            .checkpoint_builtin(session, first, 4, &lease)
            .await
            .unwrap();
        assert_eq!(
            store.builtin_context_at(session, first, 0).await.unwrap(),
            None
        );
        assert_eq!(
            store.builtin_context_at(session, first, 3).await.unwrap(),
            Some(Bytes::from_static(b"earlier"))
        );
        assert_eq!(
            store.builtin_context_at(session, first, 4).await.unwrap(),
            Some(Bytes::from_static(b"new"))
        );
        store.substrate.run_gc(Some(lease.volume)).await.unwrap();
        store
            .rewind_builtin(session, first, 1, &lease)
            .await
            .unwrap();
        let view = store.open_view(volume).await.unwrap();
        assert_eq!(view.get(&state).await.unwrap().unwrap(), "old");
        assert_eq!(
            view.row_blobs(&state).await.unwrap(),
            std::slice::from_ref(&reference)
        );
        assert_eq!(view.get_blob(&reference).await.unwrap(), "original context");
        assert_eq!(view.get(&fresh).await.unwrap(), None);
        for key in [sibling_state, artifact, decision, dispatch] {
            assert_eq!(view.get(&key).await.unwrap().unwrap(), "new");
        }
    }
}
