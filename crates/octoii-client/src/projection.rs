//! Session data from a single verified read-only volume snapshot.
use std::{cmp::Reverse, collections::BinaryHeap, fmt};

use octoii_core::proc_kernel::{
    DispatchId, DriverKind, HostId, MobileApprovalReceipt, MobileApprovalStatus, ProcInstance,
    ProcRecord, PtySnapshot, PtySnapshotPage, SessionId, SessionRecord, TranscriptItem,
    TranscriptPosition, TranscriptProjection, is_mobile_approval,
};
use octoii_storage::{
    BlobRef, Cursor, InboxEntry, OctoiiStore, ReadOnlyEnvelope, ReadView, ScanOrder, SessionKey,
    StoreError, Volume, VolumeReader,
};

const PROC_PAGE: usize = 64;
const INBOX_HEAD_LIMIT: usize = 16;
const APPROVAL_RECEIPT_LIMIT: usize = 64;

/// Inbox and approval-receipt states displayed by Workbench.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingState {
    PendingHost,
    Expired,
    Accepted,
    Rejected,
    Executed,
    Failed,
    Unknown,
}

impl From<MobileApprovalStatus> for PendingState {
    fn from(status: MobileApprovalStatus) -> Self {
        match status {
            MobileApprovalStatus::Accepted => Self::Accepted,
            MobileApprovalStatus::Expired => Self::Expired,
            MobileApprovalStatus::Rejected => Self::Rejected,
            MobileApprovalStatus::Executed => Self::Executed,
            MobileApprovalStatus::Failed => Self::Failed,
            MobileApprovalStatus::Unknown => Self::Unknown,
        }
    }
}

pub struct PendingIntent {
    pub intent: InboxEntry,
    pub state: PendingState,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ApprovalKey {
    pub sender: HostId,
    pub id: DispatchId,
}

impl fmt::Display for ApprovalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.sender, hex::encode(self.id.0))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApprovalActivity {
    pub key: ApprovalKey,
    pub state: PendingState,
    /// True when the state comes from a committed resident receipt.
    pub settled_by_host: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalSnapshot {
    pub session: SessionRecord,
    pub activity: Vec<ApprovalActivity>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ProcTranscript {
    pub instance: ProcInstance,
    pub items: Vec<(u64, TranscriptItem)>,
    pub provisional: Vec<TranscriptItem>,
    pub cold_gap: Option<BlobRef>,
    /// The tail stopped at the read limit before reaching the oldest record.
    pub has_older_items: bool,
}

pub struct SessionProjection {
    pub session: SessionRecord,
    pub cursor: Cursor,
    pub procs: Vec<ProcRecord>,
    pub transcripts: Vec<ProcTranscript>,
    pub pending: Vec<PendingIntent>,
    /// The most recently consumed approvals, with their current receipt status.
    pub approval_receipts: Vec<MobileApprovalReceipt>,
}

impl SessionProjection {
    pub fn approval_activity(&self) -> impl Iterator<Item = ApprovalActivity> + '_ {
        approval_activity(&self.pending, &self.approval_receipts)
    }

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
    let session = session_record(&view, id).await?;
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
    for proc in procs
        .iter()
        .filter(|proc| tail_per_proc != 0 && proc.driver.has_transcript())
    {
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
            provisional: Vec::new(),
            cold_gap: page.cold_gap,
            has_older_items: page.next_cursor.is_some(),
        });
    }
    let (pending, approval_receipts) = read_approvals(&view, now_ms).await?;
    Ok(SessionProjection {
        session,
        cursor: view.cursor().clone(),
        procs,
        transcripts,
        pending,
        approval_receipts,
    })
}

/// Reads approval activity without scanning Proc records or transcript tails.
pub async fn read_approval_activity(
    view: &impl ReadView,
    session: SessionId,
    now_ms: u64,
) -> Result<ApprovalSnapshot, StoreError> {
    let session = session_record(view, session).await?;
    let (pending, receipts) = read_approvals(view, now_ms).await?;
    Ok(ApprovalSnapshot {
        session,
        activity: approval_activity(&pending, &receipts).collect(),
    })
}

async fn session_record(view: &impl ReadView, id: SessionId) -> Result<SessionRecord, StoreError> {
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
    Ok(session)
}

fn approval_activity<'a>(
    pending: &'a [PendingIntent],
    receipts: &'a [MobileApprovalReceipt],
) -> impl Iterator<Item = ApprovalActivity> + 'a {
    pending
        .iter()
        .filter(|pending| is_mobile_approval(&pending.intent.payload))
        .map(|pending| ApprovalActivity {
            key: ApprovalKey {
                sender: HostId(pending.intent.sender.0),
                id: DispatchId(pending.intent.id),
            },
            state: pending.state,
            settled_by_host: false,
        })
        .chain(
            receipts
                .iter()
                .filter(|receipt| is_mobile_approval(&receipt.signed))
                .map(|receipt| ApprovalActivity {
                    key: ApprovalKey {
                        sender: receipt.sender,
                        id: receipt.id,
                    },
                    state: receipt.status.into(),
                    settled_by_host: true,
                }),
        )
}

async fn read_approvals(
    view: &impl ReadView,
    now_ms: u64,
) -> Result<(Vec<PendingIntent>, Vec<MobileApprovalReceipt>), StoreError> {
    let page = view
        .scan_prefix(
            b"approvals/recent/",
            ScanOrder::Desc,
            None,
            APPROVAL_RECEIPT_LIMIT,
        )
        .await?;
    if let Some(blob) = page.cold_gap {
        return Err(StoreError::ColdSegmentUnavailable { blob });
    }
    let mut receipts = Vec::with_capacity(page.entries.len());
    for (key, value) in page.entries {
        let Some(SessionKey::ApprovalReceiptIndex { sender, id, .. }) = SessionKey::decode(&key)
        else {
            return Err(invalid("invalid approval receipt index key"));
        };
        if !value.is_empty() {
            return Err(invalid("nonempty approval receipt index value"));
        }
        let receipt = read_receipt(view, sender, id)
            .await?
            .ok_or_else(|| invalid("approval receipt index is missing its receipt"))?;
        receipts.push(receipt);
    }

    let mut pending = Vec::new();
    let intents = view
        .read_inbox_pending(INBOX_HEAD_LIMIT)
        .await?
        .into_iter()
        .flat_map(|batch| batch.entries);
    for intent in intents {
        let sender = intent.sender.0;
        let id = intent.id;
        if receipts
            .iter()
            .any(|receipt| receipt.sender.0 == sender && receipt.id.0 == id)
        {
            continue;
        }
        // A receipt outside the recent index page still supersedes its detached proposal.
        if read_receipt(view, sender, id).await?.is_some() {
            continue;
        }
        pending.push(PendingIntent {
            state: if intent.expires_ms.is_some_and(|expiry| expiry <= now_ms) {
                PendingState::Expired
            } else {
                PendingState::PendingHost
            },
            intent,
        });
    }
    Ok((pending, receipts))
}

async fn read_receipt(
    view: &impl ReadView,
    sender: [u8; 32],
    id: [u8; 16],
) -> Result<Option<MobileApprovalReceipt>, StoreError> {
    let key = SessionKey::ApprovalReceipt { sender, id }.encode();
    view.get(&key)
        .await?
        .map(|value| decode_receipt(&key, &value))
        .transpose()
}

fn decode_receipt(key: &[u8], value: &[u8]) -> Result<MobileApprovalReceipt, StoreError> {
    let receipt: MobileApprovalReceipt = decode(value)?;
    if SessionKey::decode(key)
        != Some(SessionKey::ApprovalReceipt {
            sender: receipt.sender.0,
            id: receipt.id.0,
        })
    {
        return Err(invalid("approval receipt does not match its Session key"));
    }
    Ok(receipt)
}

fn invalid(reason: &str) -> StoreError {
    StoreError::InvalidOperation {
        reason: reason.into(),
    }
}

/// Pages an exact PTY instance from a verified Session read view.
pub async fn read_pty_snapshots(
    view: &impl ReadView,
    session: SessionId,
    instance: ProcInstance,
    after: Option<u64>,
) -> Result<PtySnapshotPage, StoreError> {
    let key = SessionKey::Proc(instance.proc_id.0).encode();
    let proc: ProcRecord = decode(&view.get(&key).await?.ok_or(StoreError::Unauthorized)?)?;
    if proc.session_id != session
        || proc.instance() != instance
        || !matches!(proc.driver, DriverKind::Pty { .. })
    {
        return Err(StoreError::Unauthorized);
    }
    let prefix = SessionKey::log_prefix(instance.proc_id.0);
    let after = after.map(|seq| {
        SessionKey::Log {
            proc: instance.proc_id.0,
            seq,
        }
        .encode()
    });
    let page = view
        .scan_prefix(&prefix, ScanOrder::Asc, after.as_deref(), 16)
        .await?;
    let mut snapshots = Vec::with_capacity(page.entries.len());
    let mut scanned = None;
    for (key, value) in page.entries {
        let Some(SessionKey::Log { proc, seq }) = SessionKey::decode(&key) else {
            return Err(invalid("invalid settled PTY snapshot key"));
        };
        let row: PtySnapshot = decode(&value)?;
        if proc != instance.proc_id.0
            || row.target.proc_id != instance.proc_id
            || !PtySnapshot::valid_text(&row.visible_text)
        {
            return Err(invalid("invalid settled PTY snapshot row"));
        }
        if row.target == instance {
            snapshots.push((seq, row));
        }
        scanned = Some(seq);
    }
    let cold_gap = page.cold_gap.is_some();
    let next_after = (page.next_cursor.is_some() || cold_gap)
        .then_some(scanned)
        .flatten();
    Ok(PtySnapshotPage {
        snapshots,
        next_after,
        cold_gap,
    })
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
        AccessMode, AccountSource, DispatchId, HostId as ProcHost, ItemId, MessageRole, ProcId,
        ProcKind, ProcState, PtySnapshotTrigger, RunId, TranscriptContent, TranscriptKey, WorkMode,
        WorkspaceId,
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
        for number in [5, 6, 8] {
            let proc = ProcRecord {
                id: ProcId([number; 16]),
                instance_gen: 1,
                display_ref: format!("p{number}"),
                alias: None,
                session_id: session.id,
                kind: ProcKind::Agent,
                spawned_by: None,
                host: ProcHost(host.0),
                driver: if number == 8 {
                    DriverKind::Pty { agent: None }
                } else {
                    DriverKind::Builtin
                },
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
            if number == 8 {
                let snapshot = PtySnapshot {
                    target: proc.instance(),
                    trigger: PtySnapshotTrigger::Done,
                    visible_text: "offline screen".into(),
                };
                writes.push(put(
                    SessionKey::Log {
                        proc: proc.id.0,
                        seq: 1,
                    },
                    postcard::to_stdvec(&snapshot).unwrap().into(),
                ));
                continue;
            }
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
        let pty = ProcInstance {
            proc_id: ProcId([8; 16]),
            instance_gen: 1,
        };
        let screen_view = reader.open_view(reader.volume_id(volume)).await.unwrap();
        let screens = read_pty_snapshots(&screen_view, session.id, pty, None)
            .await
            .unwrap();
        assert_eq!(screens.snapshots[0].1.visible_text, "offline screen");
        assert_eq!(screens.snapshots[0].1.target, pty);
        assert_eq!(view.pending.len(), 1);
        assert_eq!(view.pending[0].state, PendingState::Expired);
        assert_eq!(view.pending[0].intent.payload.as_ref(), b"offline request");
        assert!(view.approval_receipts.is_empty());
        assert!(matches!(
            reader.open_view(reader.volume_id(Volume::Secrets)).await,
            Err(StoreError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn recent_receipts_use_consumption_order_and_all_receipts_supersede_pending_intents() {
        let host = HostId([1; 32]);
        let mobile = HostId([2; 32]);
        let other_mobile = HostId([3; 32]);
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
            title: "Approvals".into(),
            created_ms: 10,
        };
        let volume = Volume::Session(session.id.0);
        writer.open_volume(volume).await.unwrap();
        let lease = writer.acquire_lease(volume, 50).await.unwrap();
        let head = writer
            .commit(
                volume,
                &lease,
                None,
                vec![WriteOp::Put {
                    key: SessionKey::Meta.encode(),
                    value: postcard::to_stdvec(&session).unwrap().into(),
                    blobs: Vec::new(),
                }],
            )
            .await
            .unwrap();
        for (sender, id) in [
            (mobile, [0; 16]),
            (mobile, [u8::MAX; 16]),
            (other_mobile, [0; 16]),
        ] {
            let peer = OctoiiStore::daemon_writer(memory.for_host(sender, clock), host);
            peer.enqueue(
                volume,
                InboxEntry {
                    id,
                    sender,
                    hlc_ms: 10,
                    base_cursor: Some(head.clone()),
                    expires_ms: Some(12),
                    payload: Bytes::from_static(b"offline request"),
                    blobs: Vec::new(),
                },
                Vec::new(),
            )
            .await
            .unwrap();
        }
        let reader = OctoiiStore::read_only(memory, writer.read_only_envelope([volume]).unwrap());
        let projection = read_session(&reader, session.id, 0, 11).await.unwrap();
        assert!(projection.approval_receipts.is_empty());
        assert_eq!(projection.pending.len(), 3);
        assert!(
            projection
                .pending
                .iter()
                .all(|intent| intent.state == PendingState::PendingHost)
        );

        let receipt = |id, status| MobileApprovalReceipt {
            sender: ProcHost(mobile.0),
            id: DispatchId(id),
            status,
            signed: vec![1, 2, 3],
        };
        let oldest = receipt([0; 16], MobileApprovalStatus::Expired);
        let head = writer
            .commit(volume, &lease, Some(&head), vec![put_receipt(&oldest)])
            .await
            .unwrap();
        let projection = read_session(&reader, session.id, 0, 11).await.unwrap();
        assert!(projection.approval_receipts.is_empty());
        assert_eq!(projection.pending.len(), 2);
        assert!(
            projection
                .pending
                .iter()
                .all(|pending| (pending.intent.sender, pending.intent.id) != (mobile, [0; 16]))
        );

        let mut writes = vec![put_receipt_index(&oldest, 255)];
        for number in 1..APPROVAL_RECEIPT_LIMIT as u8 {
            let filler = receipt([number; 16], MobileApprovalStatus::Rejected);
            writes.push(put_receipt(&filler));
            writes.push(put_receipt_index(&filler, 512 - u64::from(number)));
        }
        let newest = receipt([u8::MAX; 16], MobileApprovalStatus::Accepted);
        writes.push(put_receipt(&newest));
        writes.push(put_receipt_index(&newest, 512));
        let head = writer
            .commit(volume, &lease, Some(&head), writes)
            .await
            .unwrap();
        let projection = read_session(&reader, session.id, 0, 12).await.unwrap();
        assert_eq!(projection.approval_receipts.len(), APPROVAL_RECEIPT_LIMIT);
        let accepted = &projection.approval_receipts[0];
        assert_eq!(accepted, &newest);
        assert_eq!(PendingState::from(accepted.status), PendingState::Accepted);
        assert_eq!(projection.approval_receipts[1].id, DispatchId([1; 16]));
        assert!(!projection.approval_receipts.contains(&oldest));
        assert_eq!(projection.pending.len(), 1);
        assert_eq!(projection.pending[0].intent.sender, other_mobile);
        assert_eq!(projection.pending[0].intent.id, [0; 16]);
        assert_eq!(projection.pending[0].state, PendingState::Expired);

        writer
            .commit(
                volume,
                &lease,
                Some(&head),
                vec![put_receipt(&receipt(
                    [u8::MAX; 16],
                    MobileApprovalStatus::Executed,
                ))],
            )
            .await
            .unwrap();
        let projection = read_session(&reader, session.id, 0, 13).await.unwrap();
        assert_eq!(
            PendingState::from(projection.approval_receipts[0].status),
            PendingState::Executed,
        );
        assert_eq!(projection.pending.len(), 1);
    }

    #[tokio::test]
    async fn recent_receipt_index_rejects_a_missing_canonical_receipt() {
        let host = HostId([1; 32]);
        let memory = MemVolumeStore::new(host, || HlcTimestamp {
            physical_ms: 10,
            logical: 0,
            node_id: 1,
        });
        let writer = OctoiiStore::daemon_writer(memory, host);
        let volume = Volume::Session([2; 16]);
        writer.open_volume(volume).await.unwrap();
        let lease = writer.acquire_lease(volume, 50).await.unwrap();
        let receipt = MobileApprovalReceipt {
            sender: ProcHost([3; 32]),
            id: DispatchId([4; 16]),
            status: MobileApprovalStatus::Accepted,
            signed: vec![1, 2, 3],
        };
        writer
            .commit(volume, &lease, None, vec![put_receipt_index(&receipt, 10)])
            .await
            .unwrap();
        let view = writer.open_view(volume).await.unwrap();
        assert!(matches!(
            read_approvals(&view, 10).await,
            Err(StoreError::InvalidOperation { .. })
        ));
    }

    #[test]
    fn receipt_rejects_a_mismatched_sender_or_dispatch_id() {
        let receipt = MobileApprovalReceipt {
            sender: ProcHost([1; 32]),
            id: DispatchId([2; 16]),
            status: MobileApprovalStatus::Executed,
            signed: vec![1, 2, 3],
        };
        let value = postcard::to_stdvec(&receipt).unwrap();
        for (sender, id) in [([3; 32], receipt.id.0), (receipt.sender.0, [4; 16])] {
            let key = SessionKey::ApprovalReceipt { sender, id }.encode();
            assert!(matches!(
                decode_receipt(&key, &value),
                Err(StoreError::InvalidOperation { .. })
            ));
        }
    }

    fn put_receipt(receipt: &MobileApprovalReceipt) -> WriteOp {
        WriteOp::Put {
            key: SessionKey::ApprovalReceipt {
                sender: receipt.sender.0,
                id: receipt.id.0,
            }
            .encode(),
            value: postcard::to_stdvec(receipt).unwrap().into(),
            blobs: Vec::new(),
        }
    }

    fn put_receipt_index(receipt: &MobileApprovalReceipt, time_ms: u64) -> WriteOp {
        WriteOp::Put {
            key: SessionKey::ApprovalReceiptIndex {
                time_ms,
                sender: receipt.sender.0,
                id: receipt.id.0,
            }
            .encode(),
            value: Bytes::new(),
            blobs: Vec::new(),
        }
    }
}
