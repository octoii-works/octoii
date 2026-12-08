//! Fenced replay journals, bounded to one active script per Proc.

use bytes::Bytes;
use octoii_core::{
    DispatchId, EntryBody, EntryId, EntryKey, ExecState, GateError, HostId, ProcAction, ProcClaims,
    ProcEntry, ProcId, ProcRecord, RunId, SessionId,
};
use octoii_protocol::approval::{ApprovalChoice, ApprovalTicket};
use octoii_storage::{
    ReadView, ScanOrder, Volume, WriteOp,
    codec::{RecordFamily, VersionedRecord, families},
    keys::{CODE_MODE_PREFIX, StoreKey},
};
use serde::{Deserialize, Serialize};

pub(crate) use crate::automation::worker_pool::ScriptOutcome as CodeOutcome;
use crate::peer_mesh::peer_management::PreparedChange;

use super::{LEASE_MS, Result, StateStore, StoreActor, decode, invalid_store, put};

pub(crate) const MAX_SOURCE: usize = 64 * 1024;
pub(crate) const MAX_CALLS: usize = 32;
const MAX_CALL_ARGUMENTS: usize = 32 * 1024;
// JSON can use six ASCII bytes to encode one control byte. Reserve room
// for the target and bounded artifact references as well.
pub(crate) const MAX_MAILBOX_ARGUMENTS: usize =
    6 * octoii_protocol::orchestration::MAX_SEND_BODY_BYTES + MAX_CALL_ARGUMENTS;

pub(crate) fn call_arguments_fit(function: &str, bytes: usize) -> bool {
    bytes
        <= if function == "proc.send" {
            MAX_MAILBOX_ARGUMENTS
        } else {
            MAX_CALL_ARGUMENTS
        }
}
pub(crate) const MAX_SETTLEMENT: usize = 20_000;
const MAX_JOURNAL: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct CodeModeJournal {
    pub(crate) run: DispatchId,
    pub(crate) claims: ProcClaims,
    pub(crate) checkout_generation: u64,
    pub(crate) source: String,
    pub(crate) seed: u64,
    pub(crate) start_time_ms: i64,
    pub(crate) search_catalog_digest: [u8; 32],
    pub(crate) batches: Vec<SettlementBatch>,
    pub(crate) waiting: Vec<Intent>,
}

impl VersionedRecord for CodeModeJournal {
    const FAMILY: RecordFamily = families::CODE_MODE_JOURNAL;
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SettlementBatch {
    pub(crate) calls: Vec<RecordedCall>,
    pub(crate) results: Vec<CodeOutcome>,
    pub(crate) resume_time_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RecordedCall {
    pub(crate) id: u32,
    pub(crate) function: String,
    pub(crate) arguments: String,
}

impl From<octoii_script::Call> for RecordedCall {
    fn from(call: octoii_script::Call) -> Self {
        Self {
            id: call.id,
            function: call.function,
            arguments: call.arguments,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Intent {
    pub(crate) call: RecordedCall,
    pub(crate) state: IntentState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum IntentState {
    Ready,
    InFlight,
    Approval {
        ticket: Box<ApprovalTicket>,
        policy_digest: [u8; 32],
        target_digest: [u8; 32],
    },
    Settled(CodeOutcome),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct ToolApproval {
    pub(crate) run: DispatchId,
    pub(crate) call: RecordedCall,
    pub(crate) policy_digest: [u8; 32],
    pub(crate) catalog_digest: [u8; 32],
    pub(crate) target_digest: [u8; 32],
}

impl CodeModeJournal {
    pub(crate) fn start_batch(&mut self, calls: Vec<RecordedCall>) -> Result<()> {
        let completed = self
            .batches
            .iter()
            .map(|batch| batch.calls.len())
            .sum::<usize>();
        let argument_bytes = self
            .batches
            .iter()
            .flat_map(|batch| &batch.calls)
            .chain(&calls)
            .map(|call| call.arguments.len())
            .sum::<usize>();
        if !self.waiting.is_empty()
            || calls.is_empty()
            || completed + calls.len() > MAX_CALLS
            || argument_bytes > MAX_CALLS * MAX_CALL_ARGUMENTS
            || calls
                .iter()
                .any(|call| !call_arguments_fit(&call.function, call.arguments.len()))
        {
            return Err(
                GateError::InvalidRequest("script exceeded its tool call budget".into()).into(),
            );
        }
        self.waiting = calls
            .into_iter()
            .map(|call| Intent {
                call,
                state: IntentState::Ready,
            })
            .collect();
        Ok(())
    }

    pub(crate) fn settle_batch(&mut self, resume_time_ms: i64) -> Result<()> {
        let mut calls = Vec::with_capacity(self.waiting.len());
        let mut results = Vec::with_capacity(self.waiting.len());
        for intent in &self.waiting {
            let IntentState::Settled(outcome) = &intent.state else {
                return Err(GateError::InvalidTransition.into());
            };
            calls.push(intent.call.clone());
            results.push(outcome.clone());
        }
        if calls.is_empty() {
            return Err(GateError::InvalidTransition.into());
        }
        self.waiting.clear();
        self.batches.push(SettlementBatch {
            calls,
            results,
            resume_time_ms,
        });
        Ok(())
    }

    pub(crate) fn effect_id(&self, id: u32) -> DispatchId {
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/code-mode-effect");
        hash.update(&self.claims.session.0);
        hash.update(&self.claims.instance.proc_id.0);
        hash.update(&self.claims.instance.instance_gen.to_be_bytes());
        hash.update(&self.run.0);
        hash.update(&id.to_be_bytes());
        let mut effect = [0; 16];
        effect.copy_from_slice(&hash.finalize().as_bytes()[..16]);
        DispatchId(effect)
    }

    pub(crate) fn approval(
        &self,
        index: usize,
        policy_digest: [u8; 32],
        target_digest: [u8; 32],
    ) -> PreparedChange {
        PreparedChange::ToolCall(ToolApproval {
            run: self.run,
            call: self.waiting[index].call.clone(),
            policy_digest,
            catalog_digest: self.search_catalog_digest,
            target_digest,
        })
    }

    fn key(&self) -> Bytes {
        StoreKey::CodeMode(self.claims.instance.proc_id.0).encode()
    }

    fn volume(&self) -> Volume {
        Volume::Session(self.claims.session.0)
    }
}

impl StateStore {
    async fn put_code_mode(
        &self,
        expected: Option<&CodeModeJournal>,
        journal: &CodeModeJournal,
    ) -> Result<()> {
        let write = put(journal.key(), journal)?;
        if !matches!(&write, WriteOp::Put { value, .. } if value.len() <= MAX_JOURNAL) {
            return Err(
                GateError::InvalidRequest("script exceeded its journal budget".into()).into(),
            );
        }
        if expected.is_some_and(|old| old.run != journal.run || old.claims != journal.claims) {
            return Err(GateError::StaleInstance.into());
        }
        self.commit(
            journal.volume(),
            vec![expect(expected, journal.key())?, write],
        )
        .await
    }

    async fn code_mode_journal(
        &self,
        session: SessionId,
        proc: ProcId,
    ) -> Result<Option<CodeModeJournal>> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let key = StoreKey::CodeMode(proc.0).encode();
        view.get(&key)
            .await?
            .as_deref()
            .map(|bytes| decode_journal(session, &key, bytes))
            .transpose()
    }

    async fn code_mode_journals(&self, session: SessionId) -> Result<Vec<CodeModeJournal>> {
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let mut journals = Vec::new();
        let mut cursor = None;
        loop {
            let page = view
                .scan_prefix(CODE_MODE_PREFIX, ScanOrder::Asc, cursor.as_deref(), 64)
                .await?;
            for (key, bytes) in page.entries {
                journals.push(decode_journal(session, &key, &bytes)?);
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(journals);
            }
        }
    }

    async fn finish_code_mode(
        &self,
        journal: &CodeModeJournal,
        record: &ProcRecord,
        report: String,
        succeeded: bool,
    ) -> Result<()> {
        if record.id != journal.claims.instance.proc_id
            || record.session_id != journal.claims.session
        {
            return Err(GateError::StaleInstance.into());
        }
        let volume = journal.volume();
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let key = journal.key();
        let mut writes = vec![expect(Some(journal), key.clone())?, WriteOp::Delete { key }];
        let entry = ProcEntry {
            key: EntryKey {
                run_id: RunId(hex::encode(journal.run.0)),
                entry_id: EntryId("code-mode".into()),
            },
            dispatch_id: Some(journal.run),
            revision: 1,
            timestamp_ms: None,
            body: EntryBody::Action(ProcAction::ToolCall {
                name: "execute".into(),
                state: if succeeded {
                    ExecState::Completed
                } else {
                    ExecState::Failed
                },
                summary: Some(report),
            }),
        };
        self.append_entries(record, Some(journal.run), &[entry], &view, &mut writes)
            .await?;
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        Ok(())
    }

    async fn request_code_mode_approval(
        &self,
        host: HostId,
        mut journal: CodeModeJournal,
        index: usize,
        policy_digest: [u8; 32],
        target_digest: [u8; 32],
        now_ms: u64,
    ) -> Result<CodeModeJournal> {
        let intent = journal
            .waiting
            .get(index)
            .ok_or(GateError::InvalidTransition)?;
        if intent.state != IntentState::InFlight {
            return Err(GateError::InvalidTransition.into());
        }
        let volume = journal.volume();
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let id = journal.effect_id(intent.call.id);
        let row = self.new_operator_approval(
            host,
            &journal.claims,
            journal.checkout_generation,
            journal.approval(index, policy_digest, target_digest),
            id,
            now_ms,
            &lease,
        )?;
        let key = journal.key();
        let approval_key = StoreKey::OperatorApproval(id.0).encode();
        let expected = expect(Some(&journal), key.clone())?;
        journal.waiting[index].state = IntentState::Approval {
            ticket: Box::new(row.review.ticket.clone()),
            policy_digest,
            target_digest,
        };
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![
                    expected,
                    WriteOp::ExpectAbsent {
                        key: approval_key.clone(),
                    },
                    put(approval_key, &row)?,
                    put(key, &journal)?,
                ],
            )
            .await?;
        Ok(journal)
    }
}

fn decode_journal(session: SessionId, key: &[u8], bytes: &[u8]) -> Result<CodeModeJournal> {
    if bytes.len() > MAX_JOURNAL {
        return Err(invalid_store("CodeMode record exceeds its limit"));
    }
    let journal: CodeModeJournal = decode(bytes)?;
    if journal.claims.session != session || journal.key().as_ref() != key {
        return Err(invalid_store("CodeMode record belongs to another scope"));
    }
    Ok(journal)
}

fn expect(journal: Option<&CodeModeJournal>, key: Bytes) -> Result<WriteOp> {
    if let Some(journal) = journal {
        let bytes = octoii_storage::codec::encode_record(journal)?;
        Ok(WriteOp::ExpectHash {
            key,
            blake3: *blake3::hash(&bytes).as_bytes(),
        })
    } else {
        Ok(WriteOp::ExpectAbsent { key })
    }
}

impl StoreActor {
    pub(crate) async fn put_code_mode(
        &self,
        expected: Option<CodeModeJournal>,
        journal: CodeModeJournal,
    ) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move { store.put_code_mode(expected.as_ref(), &journal).await })
        })
        .await
    }

    pub(crate) async fn code_mode_journal(
        &self,
        session: SessionId,
        proc: ProcId,
    ) -> Result<Option<CodeModeJournal>> {
        self.call(move |store| {
            Box::pin(async move { store.code_mode_journal(session, proc).await })
        })
        .await
    }

    pub(crate) async fn code_mode_journals(
        &self,
        session: SessionId,
    ) -> Result<Vec<CodeModeJournal>> {
        self.call(move |store| Box::pin(async move { store.code_mode_journals(session).await }))
            .await
    }

    pub(crate) async fn finish_code_mode(
        &self,
        journal: CodeModeJournal,
        record: ProcRecord,
        report: String,
        succeeded: bool,
    ) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move {
                store
                    .finish_code_mode(&journal, &record, report, succeeded)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn request_code_mode_approval(
        &self,
        host: HostId,
        journal: CodeModeJournal,
        index: usize,
        policy: [u8; 32],
        target_digest: [u8; 32],
        now_ms: u64,
    ) -> Result<CodeModeJournal> {
        self.call(move |store| {
            Box::pin(async move {
                store
                    .request_code_mode_approval(host, journal, index, policy, target_digest, now_ms)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn code_mode_choice(
        &self,
        host: HostId,
        ticket: ApprovalTicket,
        action: PreparedChange,
        now_ms: u64,
    ) -> Result<Option<ApprovalChoice>> {
        self.call(move |store| {
            Box::pin(async move {
                store
                    .operator_approval_choice(host, &ticket, &action, now_ms)
                    .await
            })
        })
        .await
    }
}
