//! Session data from a single verified read-only volume snapshot.
use std::{cmp::Reverse, collections::BinaryHeap};

use octoii_core::proc_kernel::{
    ProcInstance, ProcRecord, SessionId, SessionRecord, TranscriptItem, TranscriptPosition,
    TranscriptProjection,
};
use octoii_storage::{
    BlobRef, Cursor, InboxEntry, OctoiiStore, ReadOnlyEnvelope, ReadView, ScanOrder, SessionKey,
    StoreError, Volume, VolumeReader,
};

const PROC_PAGE: usize = 64;
const INBOX_HEAD_LIMIT: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingState {
    PendingHost,
    Expired,
}

pub struct PendingIntent {
    pub intent: InboxEntry,
    pub state: PendingState,
}

pub struct ProcTranscript {
    pub instance: ProcInstance,
    pub items: Vec<(u64, TranscriptItem)>,
    pub cold_gap: Option<BlobRef>,
}

pub struct SessionProjection {
    pub session: SessionRecord,
    pub cursor: Cursor,
    pub procs: Vec<ProcRecord>,
    pub transcripts: Vec<ProcTranscript>,
    pub pending: Vec<PendingIntent>,
}

impl SessionProjection {
    /// Merge already sorted Proc tails. Positions are local to a Proc, so
    /// ties use its stable identity rather than arrival order.
    pub fn timeline(&self) -> impl Iterator<Item = (ProcInstance, u64, &TranscriptItem)> {
        let mut queue = BinaryHeap::new();
        let order = |column: usize, row: usize| {
            let stream = &self.transcripts[column];
            (
                stream.items[row].0,
                stream.instance.proc_id,
                stream.instance.instance_gen,
                column,
                row,
            )
        };
        for (column, stream) in self.transcripts.iter().enumerate() {
            if !stream.items.is_empty() {
                queue.push(Reverse(order(column, 0)));
            }
        }
        std::iter::from_fn(move || {
            let Reverse((sequence, _, _, column, row)) = queue.pop()?;
            let stream = &self.transcripts[column];
            if row + 1 < stream.items.len() {
                queue.push(Reverse(order(column, row + 1)));
            }
            Some((stream.instance, sequence, &stream.items[row].1))
        })
    }
}

pub async fn read_session<R: VolumeReader>(
    reader: &OctoiiStore<R, ReadOnlyEnvelope>,
    id: SessionId,
    tail_per_proc: usize,
    now_ms: u64,
) -> Result<SessionProjection, StoreError> {
    let view = reader
        .open_view(reader.volume_id(Volume::Session(id.0)))
        .await?;
    let session: SessionRecord = decode(
        &view
            .get(b"meta")
            .await?
            .ok_or_else(|| invalid("missing Session record"))?,
    )?;
    if session.id != id {
        return Err(invalid(
            "Session record does not match the requested volume",
        ));
    }
    let mut procs = Vec::new();
    let mut after = None;
    loop {
        let page = view
            .scan_prefix(b"procs/", ScanOrder::Asc, after.as_deref(), PROC_PAGE)
            .await?;
        for (key, value) in page.entries {
            let proc: ProcRecord = decode(&value)?;
            if proc.session_id != id
                || SessionKey::decode(&key) != Some(SessionKey::Proc(proc.id.0))
            {
                return Err(invalid("Proc record is outside its Session or key"));
            }
            procs.push(proc);
        }
        if let Some(blob) = page.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob });
        }
        let Some(next) = page.next_cursor else { break };
        after = Some(next);
    }
    let mut transcripts = Vec::with_capacity(procs.len());
    for proc in procs.iter().filter(|_| tail_per_proc != 0) {
        let page = view
            .scan_prefix(
                &SessionKey::log_prefix(proc.id.0),
                ScanOrder::Desc,
                None,
                tail_per_proc.min(4096),
            )
            .await?;
        let mut fold = TranscriptProjection::default();
        let mut positions = std::collections::BTreeMap::new();
        for (key, value) in page.entries {
            let Some(SessionKey::Log {
                proc: log_proc,
                seq,
            }) = SessionKey::decode(&key)
            else {
                return Err(invalid("invalid transcript key"));
            };
            if log_proc != proc.id.0 {
                return Err(invalid("transcript is outside its Proc"));
            }
            let item: TranscriptItem = decode(&value)?;
            positions
                .entry(item.key.clone())
                .and_modify(|first: &mut u64| *first = (*first).min(seq))
                .or_insert(seq);
            fold.apply_committed(
                TranscriptPosition {
                    source_seq: seq,
                    item_offset: 0,
                },
                item,
            );
        }
        transcripts.push(ProcTranscript {
            instance: proc.instance(),
            items: fold
                .into_items()
                .map(|item| (positions[&item.key], item))
                .collect(),
            cold_gap: page.cold_gap,
        });
    }
    let pending = view
        .read_inbox_pending(INBOX_HEAD_LIMIT)
        .await?
        .into_iter()
        .flat_map(|batch| batch.entries)
        .map(|intent| PendingIntent {
            state: if intent.expires_ms.is_some_and(|expiry| expiry <= now_ms) {
                PendingState::Expired
            } else {
                PendingState::PendingHost
            },
            intent,
        })
        .collect();
    Ok(SessionProjection {
        session,
        cursor: view.cursor().clone(),
        procs,
        transcripts,
        pending,
    })
}

fn invalid(reason: &str) -> StoreError {
    StoreError::InvalidOperation {
        reason: reason.into(),
    }
}

pub(crate) fn decode<T: serde::de::DeserializeOwned>(value: &[u8]) -> Result<T, StoreError> {
    let (row, rest) =
        postcard::take_from_bytes(value).map_err(|_| invalid("invalid Proc projection record"))?;
    if !rest.is_empty() {
        return Err(invalid("trailing data in Proc projection record"));
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use octoii_core::proc_kernel::{
        AccessMode, AccountSource, DriverKind, HostId as ProcHost, ItemId, MessageRole, ProcId,
        ProcKind, ProcState, RunId, TranscriptContent, TranscriptKey, WorkMode, WorkspaceId,
    };
    use octoii_storage::{HlcTimestamp, HostId, MemVolumeStore, WriteOp};

    #[tokio::test]
    async fn reader_folds_each_proc_and_keeps_an_expired_intent_unexecuted() {
        let host = HostId([1; 32]);
        let mobile = HostId([2; 32]);
        let clock = || HlcTimestamp {
            physical_ms: 10,
            logical: 0,
            node_id: 1,
        };
        let memory = MemVolumeStore::new(host, clock);
        let writer = OctoiiStore::daemon_writer(memory.clone(), host);
        let session = SessionRecord {
            id: SessionId([3; 16]),
            workspace: WorkspaceId([4; 16]),
            title: "Two executors".into(),
            created_ms: 10,
        };
        let volume = Volume::Session(session.id.0);
        writer.open_volume(volume).await.unwrap();
        let lease = writer.acquire_lease(volume, 50).await.unwrap();
        let put = |key: SessionKey<'_>, value: Bytes| WriteOp::Put {
            key: key.encode(),
            value,
            blobs: Vec::new(),
        };
        let encode = |row: &SessionRecord| Bytes::from(postcard::to_stdvec(row).unwrap());
        let mut writes = vec![put(SessionKey::Meta, encode(&session))];
        let key = TranscriptKey {
            run_id: RunId("one".into()),
            item_id: ItemId("answer".into()),
        };
        for number in [5, 6] {
            let proc = ProcRecord {
                id: ProcId([number; 16]),
                instance_gen: 1,
                display_ref: format!("p{number}"),
                alias: None,
                session_id: session.id,
                kind: ProcKind::Agent,
                spawned_by: None,
                host: ProcHost(host.0),
                driver: DriverKind::Builtin,
                account_source: AccountSource::Default,
                access_mode: AccessMode::ReadOnly,
                work_mode: WorkMode::Execute,
                state: ProcState::Idle,
                cwd_hint: String::new(),
                created_ms: 10,
                exited_ms: None,
            };
            writes.push(put(
                SessionKey::Proc(proc.id.0),
                Bytes::from(postcard::to_stdvec(&proc).unwrap()),
            ));
            for revision in [1, 2] {
                let item = TranscriptItem {
                    key: key.clone(),
                    dispatch_id: None,
                    revision,
                    content: TranscriptContent::Message {
                        role: MessageRole::Assistant,
                        markdown: format!("answer {number}/{revision}"),
                    },
                };
                writes.push(put(
                    SessionKey::Log {
                        proc: proc.id.0,
                        seq: revision,
                    },
                    Bytes::from(postcard::to_stdvec(&item).unwrap()),
                ));
            }
        }
        let head = writer.commit(volume, &lease, None, writes).await.unwrap();
        let mobile = OctoiiStore::daemon_writer(memory.for_host(mobile, clock), host);
        mobile
            .enqueue(
                volume,
                InboxEntry {
                    id: [7; 16],
                    sender: HostId([2; 32]),
                    hlc_ms: 10,
                    base_cursor: Some(head),
                    expires_ms: Some(12),
                    payload: Bytes::from_static(b"offline request"),
                    blobs: Vec::new(),
                },
                Vec::new(),
            )
            .await
            .unwrap();

        let envelope = writer.read_only_envelope([volume]).unwrap();
        let reader = OctoiiStore::read_only(memory, envelope);
        let view = read_session(&reader, session.id, 8, 13).await.unwrap();
        assert_eq!(
            view.timeline()
                .map(|(proc, seq, item)| (proc.proc_id, seq, item.revision))
                .collect::<Vec<_>>(),
            [(ProcId([5; 16]), 1, 2), (ProcId([6; 16]), 1, 2)]
        );
        assert_eq!(view.pending.len(), 1);
        assert_eq!(view.pending[0].state, PendingState::Expired);
        assert_eq!(view.pending[0].intent.payload.as_ref(), b"offline request");
        assert!(matches!(
            reader.open_view(reader.volume_id(Volume::Secrets)).await,
            Err(StoreError::Unauthorized)
        ));
    }
}
