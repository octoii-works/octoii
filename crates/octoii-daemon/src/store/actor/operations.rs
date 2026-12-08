//! Typed actor operations. Borrowed inputs are copied before crossing the mailbox.

use std::{collections::BTreeSet, path::PathBuf};

use bytes::Bytes;
use octoii_core::{
    ArtifactLink, ArtifactPointer, BlockRef, BrowserEvidence, DispatchId, FileEdit, GateError,
    HostContact, HostId, Kernel, NoticeKind, Preferences, ProcClaims, ProcEntry, ProcId,
    ProcInstance, ProcRecord, ProviderBinding, PtySnapshotPage, PtySnapshotReceipt,
    PtySnapshotTrigger, SessionId, SessionRecord, WorkspaceRegistration,
    browser::BrowserTarget,
    memory::{MemoryDraft, MemoryReply, MemoryScope, MemorySummary, NoteAuthor, RepoFingerprint},
    schedule::{ScheduleId, ScheduleRunStatus},
};
use octoii_protocol::{
    approval::{ApprovalChoice, ApprovalRequest, ApprovalTicket},
    config::CheckedConfig,
    peer::RosterRevocationReport,
    settings::{PreferenceChange, ProviderKey},
    storage::VolumeCursor,
    syscall::EntryPage,
};
use octoii_runtime::HostClock;
use octoii_storage::{Alarm, Cursor, LeaseGuard, OutboxMessage, ScanPage, WriteOp};

use crate::{
    exec::peer_management::PreparedChange,
    peer_mesh::protocol::{ExecAuthority, ExecExit, ExecTarget, OriginFence},
    store::{
        ArtifactRecord, CaptureProvenance, ExecOrigin, HostScene, LocalBinding, PendingDispatch,
        RemoteExitProjection, ScheduledInput, SessionProcs, StoredSchedule,
        artifacts::StoredArtifact, operator_approvals::OperatorApproval,
        preferences::ApprovedScripts,
    },
};

use super::{ExecReplicasHandle, Result, SessionStoreHandle, StoreActor};

impl StoreActor {
    pub(crate) async fn review_device_approval(
        &self,
        session: SessionId,
        id: DispatchId,
        clock: HostClock,
    ) -> Result<ApprovalRequest> {
        self.call(move |store| {
            Box::pin(async move { store.review_device_approval(session, id, clock).await })
        })
        .await
    }

    pub(crate) async fn submit_device_approval(
        &self,
        session: SessionId,
        id: DispatchId,
        review_digest: [u8; 32],
        choice: ApprovalChoice,
        clock: HostClock,
    ) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move {
                store
                    .submit_device_approval(session, id, review_digest, choice, clock)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn request_approval(
        &self,
        target: &ProcRecord,
        approver: HostId,
        checkout_generation: u64,
        text: String,
    ) -> Result<ApprovalTicket> {
        let target = target.clone();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .request_approval(&target, approver, checkout_generation, text)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn expire_ready_approval(
        &self,
        delivery: &OutboxMessage,
        generation: Option<u64>,
        now_hint: u64,
    ) -> Result<bool> {
        let delivery = delivery.clone();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .expire_ready_approval(&delivery, generation, now_hint)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn save_tool_artifact(
        &self,
        proc: &ProcRecord,
        encoded: &str,
    ) -> Result<ArtifactLink> {
        let proc = proc.clone();
        let encoded = encoded.to_owned();
        self.call(move |store| {
            Box::pin(async move { store.save_tool_artifact(&proc, &encoded).await })
        })
        .await
    }

    pub(crate) async fn artifact_manifest(
        &self,
        session: SessionId,
        digest: [u8; 32],
        replica: bool,
    ) -> Result<Option<StoredArtifact>> {
        self.call(move |store| {
            Box::pin(async move { store.artifact_manifest(session, digest, replica).await })
        })
        .await
    }

    pub(crate) async fn artifact_bytes(&self, pointer: ArtifactPointer) -> Result<Option<Vec<u8>>> {
        self.call(move |store| Box::pin(async move { store.artifact_bytes(pointer) }))
            .await
    }

    pub(crate) async fn cache_artifact(
        &self,
        pointer: ArtifactPointer,
        bytes: &[u8],
    ) -> Result<()> {
        let bytes = bytes.to_vec();
        self.call(move |store| Box::pin(async move { store.cache_artifact(pointer, &bytes) }))
            .await
    }

    pub(crate) async fn browser_evidence(
        &self,
        block: BlockRef,
    ) -> Result<Option<BrowserEvidence>> {
        self.call(move |store| Box::pin(async move { store.browser_evidence(block).await }))
            .await
    }

    pub(crate) async fn write_browser_evidence(
        &self,
        session: SessionId,
        proc: Option<&ProcRecord>,
        target: BrowserTarget,
        pointer: ArtifactPointer,
    ) -> Result<BrowserEvidence> {
        let proc = proc.cloned();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .write_browser_evidence(session, proc.as_ref(), target, pointer)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn record_capture_provenance(&self, record: CaptureProvenance) -> Result<()> {
        self.call(move |store| Box::pin(async move { store.record_capture_provenance(record) }))
            .await
    }

    pub(crate) async fn capture_provenance(
        &self,
        session: SessionId,
        peer: HostId,
        digest: [u8; 32],
    ) -> Result<Option<CaptureProvenance>> {
        self.call(move |store| {
            Box::pin(async move { store.capture_provenance(session, peer, digest) })
        })
        .await
    }

    pub(crate) async fn dispatch_outcome(
        &self,
        proc: &ProcRecord,
        dispatch: DispatchId,
    ) -> Result<Option<NoticeKind>> {
        let proc = proc.clone();
        self.call(move |store| {
            Box::pin(async move { store.dispatch_outcome(&proc, dispatch).await })
        })
        .await
    }

    pub(crate) async fn reserve_dispatch(
        &self,
        proc: &ProcRecord,
        prompt: &str,
        delivery: Option<&OutboxMessage>,
        checkout_generation: u64,
        artifacts: &[Bytes],
    ) -> Result<PendingDispatch> {
        let proc = proc.clone();
        let prompt = prompt.to_owned();
        let delivery = delivery.cloned();
        let artifacts = artifacts.to_vec();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .reserve_dispatch(
                        &proc,
                        &prompt,
                        delivery.as_ref(),
                        checkout_generation,
                        &artifacts,
                    )
                    .await
            })
        })
        .await
    }

    pub(crate) async fn enqueue_input(&self, message: &OutboxMessage) -> Result<()> {
        let message = message.clone();
        self.call(move |store| Box::pin(async move { store.enqueue_input(&message).await }))
            .await
    }

    pub(crate) async fn fire_alarm(&self, alarm: &Alarm) -> Result<()> {
        let alarm = alarm.clone();
        self.call(move |store| Box::pin(async move { store.fire_alarm(&alarm).await }))
            .await
    }

    pub(crate) async fn relay_input(&self, message: &OutboxMessage) -> Result<()> {
        let message = message.clone();
        self.call(move |store| Box::pin(async move { store.relay_input(&message).await }))
            .await
    }

    pub(crate) async fn finish_dispatch(
        &self,
        proc: &ProcRecord,
        dispatch: &PendingDispatch,
        status: NoticeKind,
        entries: &[ProcEntry],
    ) -> Result<Option<ProviderBinding>> {
        let proc = proc.clone();
        let dispatch = dispatch.clone();
        let entries = entries.to_vec();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .finish_dispatch(&proc, &dispatch, status, &entries)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn reconcile_dispatch(&self, proc: &ProcRecord) -> Result<()> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.reconcile_dispatch(&proc).await }))
            .await
    }

    pub(crate) async fn reset_context(
        &self,
        proc: &ProcRecord,
        summary: String,
    ) -> Result<ProviderBinding> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.reset_context(&proc, summary).await }))
            .await
    }

    pub(crate) async fn builtin_context(&self, proc: &ProcRecord) -> Result<Option<String>> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.builtin_context(&proc).await }))
            .await
    }

    pub(crate) async fn builtin_context_at(
        &self,
        proc: &ProcRecord,
        anchor: Option<u64>,
    ) -> Result<Option<String>> {
        let proc = proc.clone();
        self.call(move |store| {
            Box::pin(async move { store.builtin_context_at(&proc, anchor).await })
        })
        .await
    }

    pub(crate) async fn provider_handoff(
        &self,
        proc: &ProcRecord,
        at_seq: Option<u64>,
        include_artifacts: bool,
    ) -> Result<Option<String>> {
        let proc = proc.clone();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .provider_handoff(&proc, at_seq, include_artifacts)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn rewind_builtin(&self, proc: &ProcRecord, checkpoint: u64) -> Result<()> {
        let proc = proc.clone();
        self.call(move |store| {
            Box::pin(async move { store.rewind_builtin(&proc, checkpoint).await })
        })
        .await
    }

    pub(crate) async fn entries(&self, proc: &ProcRecord, after: Option<u64>) -> Result<EntryPage> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.entries(&proc, after).await }))
            .await
    }

    pub(crate) async fn publish_exec_authority(
        &self,
        session: SessionId,
    ) -> Result<(ExecAuthority, LeaseGuard)> {
        self.call(move |store| Box::pin(async move { store.publish_exec_authority(session).await }))
            .await
    }

    pub(crate) async fn reserved_remote_launch(
        &self,
        fence: OriginFence,
    ) -> Result<(u64, [u8; 32])> {
        self.call(move |store| Box::pin(async move { store.reserved_remote_launch(fence).await }))
            .await
    }

    pub(crate) async fn reserve_remote_launch(
        &self,
        fence: OriginFence,
        action_digest: [u8; 32],
        lease: &LeaseGuard,
    ) -> Result<()> {
        let lease = lease.clone();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .reserve_remote_launch(fence, action_digest, &lease)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn put_host_contact(&self, contact: &HostContact) -> Result<()> {
        let contact = contact.clone();
        self.call(move |store| Box::pin(async move { store.put_host_contact(&contact).await }))
            .await
    }

    pub(crate) async fn host_contacts(&self) -> Result<Vec<HostContact>> {
        self.call(move |store| Box::pin(async move { store.host_contacts().await }))
            .await
    }

    pub(crate) async fn remove_host_contact(&self, host: HostId) -> Result<()> {
        self.call(move |store| Box::pin(async move { store.remove_host_contact(host).await }))
            .await
    }

    pub(crate) async fn memory_repo_binding(
        &self,
        workspace: &WorkspaceRegistration,
    ) -> Result<Option<Option<RepoFingerprint>>> {
        let workspace = workspace.clone();
        self.call(move |store| Box::pin(async move { store.memory_repo_binding(&workspace).await }))
            .await
    }

    pub(crate) async fn bind_memory_repo(
        &self,
        workspace: &WorkspaceRegistration,
        fingerprint: Option<RepoFingerprint>,
    ) -> Result<()> {
        let workspace = workspace.clone();
        self.call(move |store| {
            Box::pin(async move { store.bind_memory_repo(&workspace, fingerprint).await })
        })
        .await
    }

    pub(crate) async fn list_memory(
        &self,
        scopes: &[MemoryScope],
        include_archived: bool,
    ) -> Result<Vec<MemorySummary>> {
        let scopes = scopes.to_vec();
        self.call(move |store| {
            Box::pin(async move { store.list_memory(&scopes, include_archived).await })
        })
        .await
    }

    pub(crate) async fn search_memory(
        &self,
        scopes: &[MemoryScope],
        query: &str,
        include_archived: bool,
    ) -> Result<Vec<MemorySummary>> {
        let scopes = scopes.to_vec();
        let query = query.to_owned();
        self.call(move |store| {
            Box::pin(async move { store.search_memory(&scopes, &query, include_archived).await })
        })
        .await
    }

    pub(crate) async fn get_memory(
        &self,
        scopes: &[MemoryScope],
        note_id: &str,
        hit_at: Option<u64>,
    ) -> Result<MemoryReply> {
        let scopes = scopes.to_vec();
        let note_id = note_id.to_owned();
        self.call(move |store| {
            Box::pin(async move { store.get_memory(&scopes, &note_id, hit_at).await })
        })
        .await
    }

    pub(crate) async fn set_memory(
        &self,
        draft: MemoryDraft,
        author: NoteAuthor,
        now_ms: u64,
    ) -> Result<MemoryReply> {
        self.call(move |store| {
            Box::pin(async move { store.set_memory(draft, author, now_ms).await })
        })
        .await
    }

    pub(crate) async fn archive_memory(
        &self,
        scope: MemoryScope,
        id: &str,
        archived: bool,
        author: NoteAuthor,
        now_ms: u64,
    ) -> Result<MemoryReply> {
        let id = id.to_owned();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .archive_memory(scope, &id, archived, author, now_ms)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn remove_memory(&self, scope: MemoryScope, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.call(move |store| Box::pin(async move { store.remove_memory(scope, &id).await }))
            .await
    }

    pub(crate) async fn memory_context(&self, scopes: &[MemoryScope]) -> Result<Option<String>> {
        let scopes = scopes.to_vec();
        self.call(move |store| Box::pin(async move { store.memory_context(&scopes).await }))
            .await
    }

    pub(crate) async fn archive_unused_memory(
        &self,
        scopes: &[MemoryScope],
        now_ms: u64,
    ) -> Result<u32> {
        let scopes = scopes.to_vec();
        self.call(move |store| {
            Box::pin(async move { store.archive_unused_memory(&scopes, now_ms).await })
        })
        .await
    }

    pub(crate) async fn session_cursor(&self, session: SessionId) -> Result<Cursor> {
        self.call(move |store| Box::pin(async move { store.session_cursor(session).await }))
            .await
    }

    pub(crate) async fn record_browser_citation(
        &self,
        target: &ProcRecord,
        text: String,
    ) -> Result<String> {
        let target = target.clone();
        self.call(move |store| {
            Box::pin(async move { store.record_browser_citation(&target, text).await })
        })
        .await
    }

    pub(crate) async fn artifact_record(
        &self,
        session_id: SessionId,
        artifact_id: &str,
    ) -> Result<Option<ArtifactRecord>> {
        let artifact_id = artifact_id.to_owned();
        self.call(move |store| {
            Box::pin(async move { store.artifact_record(session_id, &artifact_id).await })
        })
        .await
    }

    pub(crate) async fn recorded_message(
        &self,
        proc: &ProcRecord,
        seq: u64,
    ) -> Result<Option<String>> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.recorded_message(&proc, seq).await }))
            .await
    }

    pub(crate) async fn recorded_file(
        &self,
        proc: &ProcRecord,
        sequence: u64,
        path: &str,
    ) -> Result<Option<(Cursor, FileEdit)>> {
        let proc = proc.clone();
        let path = path.to_owned();
        self.call(move |store| {
            Box::pin(async move { store.recorded_file(&proc, sequence, &path).await })
        })
        .await
    }

    pub(crate) async fn verifies_cursor(
        &self,
        session: SessionId,
        from: &VolumeCursor,
    ) -> Result<bool> {
        let from = from.clone();
        self.call(move |store| Box::pin(async move { store.verifies_cursor(session, &from).await }))
            .await
    }

    pub(crate) async fn load_binding(&self, proc: ProcId) -> Result<Option<LocalBinding>> {
        self.call(move |store| Box::pin(async move { store.load_binding(proc) }))
            .await
    }

    pub(crate) async fn request_operator_approval(
        &self,
        host: HostId,
        claims: &ProcClaims,
        checkout_generation: u64,
        action: PreparedChange,
        now_ms: u64,
    ) -> Result<ApprovalTicket> {
        let claims = claims.clone();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .request_operator_approval(host, &claims, checkout_generation, action, now_ms)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn operator_approval(
        &self,
        host: HostId,
        session: SessionId,
        id: DispatchId,
        now_ms: u64,
    ) -> Result<Option<OperatorApproval>> {
        self.call(move |store| {
            Box::pin(async move { store.operator_approval(host, session, id, now_ms).await })
        })
        .await
    }

    pub(crate) async fn decide_operator_effect(
        &self,
        host: HostId,
        ticket: &ApprovalTicket,
        signed: Vec<u8>,
        review_digest: [u8; 32],
        now_ms: u64,
    ) -> Result<Option<PreparedChange>> {
        let ticket = ticket.clone();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .decide_operator_effect(host, &ticket, signed, review_digest, now_ms)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn check_operator_effect_fence(
        &self,
        host: HostId,
        ticket: &ApprovalTicket,
    ) -> Result<()> {
        let ticket = ticket.clone();
        self.call(move |store| {
            Box::pin(async move { store.operator_effect_lease(host, &ticket).await.map(drop) })
        })
        .await
    }

    pub(crate) async fn provider_key_status(&self, providers: &[&str]) -> Result<Vec<bool>> {
        let providers: Vec<_> = providers.iter().map(|item| (*item).to_owned()).collect();
        self.call(move |store| {
            Box::pin(async move {
                let providers: Vec<_> = providers.iter().map(String::as_str).collect();
                store.provider_key_status(&providers).await
            })
        })
        .await
    }

    pub(crate) async fn provider_key(&self, provider: &str) -> Result<Option<ProviderKey>> {
        let provider = provider.to_owned();
        self.call(move |store| Box::pin(async move { store.provider_key(&provider).await }))
            .await
    }

    pub(crate) async fn set_provider_key(&self, provider: &str, key: ProviderKey) -> Result<()> {
        let provider = provider.to_owned();
        self.call(move |store| {
            Box::pin(async move { store.set_provider_key(&provider, key).await })
        })
        .await
    }

    pub(crate) async fn preferences(&self) -> Result<Preferences> {
        self.call(move |store| Box::pin(async move { store.preferences().await }))
            .await
    }

    pub(crate) async fn set_preferences(&self, preferences: &Preferences) -> Result<()> {
        let preferences = preferences.clone();
        self.call(move |store| Box::pin(async move { store.set_preferences(&preferences).await }))
            .await
    }

    pub(crate) async fn change_preference(&self, change: PreferenceChange) -> Result<Preferences> {
        self.call(move |store| Box::pin(async move { store.change_preference(change).await }))
            .await
    }

    pub(crate) async fn approved_scripts(&self) -> Result<Option<ApprovedScripts>> {
        self.call(move |store| Box::pin(async move { store.approved_scripts().await }))
            .await
    }

    pub(crate) async fn approved_config(&self) -> Result<Option<CheckedConfig>> {
        self.call(move |store| Box::pin(async move { store.approved_config().await }))
            .await
    }

    pub(crate) async fn approve_config(
        &self,
        config: CheckedConfig,
        approved_at_ms: u64,
    ) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move { store.approve_config(config, approved_at_ms).await })
        })
        .await
    }

    pub(crate) async fn append_pty_snapshot(
        &self,
        proc: &ProcRecord,
        trigger: PtySnapshotTrigger,
        visible_text: String,
        background_at_ms: Option<u64>,
    ) -> Result<PtySnapshotReceipt> {
        let proc = proc.clone();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .append_pty_snapshot(&proc, trigger, visible_text, background_at_ms)
                    .await
            })
        })
        .await
    }

    pub(crate) async fn pty_snapshots(
        &self,
        proc: &ProcRecord,
        after: Option<u64>,
    ) -> Result<PtySnapshotPage> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.pty_snapshots(&proc, after).await }))
            .await
    }

    pub(crate) async fn revoke_host_rosters(&self, host: HostId) -> Result<RosterRevocationReport> {
        self.call(move |store| Box::pin(async move { store.revoke_host_rosters(host).await }))
            .await
    }

    pub(crate) async fn pending_catalog_revoke(&self, host: HostId) -> Result<bool> {
        self.call(move |store| Box::pin(async move { store.pending_catalog_revoke(host) }))
            .await
    }

    pub(crate) async fn schedule_delivery(
        &self,
        session: SessionId,
        id: DispatchId,
    ) -> Result<Option<ScheduledInput>> {
        self.call(move |store| Box::pin(async move { store.schedule_delivery(session, id).await }))
            .await
    }

    pub(crate) async fn schedules(&self, session: SessionId) -> Result<Vec<StoredSchedule>> {
        self.call(move |store| Box::pin(async move { store.schedules(session).await }))
            .await
    }

    pub(crate) async fn schedule(
        &self,
        session: SessionId,
        id: ScheduleId,
    ) -> Result<Option<StoredSchedule>> {
        self.call(move |store| Box::pin(async move { store.schedule(session, id).await }))
            .await
    }

    pub(crate) async fn write_schedule(
        &self,
        previous: Option<&StoredSchedule>,
        next: Option<&StoredSchedule>,
        writes: Vec<WriteOp>,
        notice: Option<(&ProcRecord, ProcEntry)>,
    ) -> Result<()> {
        let previous = previous.cloned();
        let next = next.cloned();
        let (notice_proc, notice_entry) = notice.map(|(proc, entry)| (proc.clone(), entry)).unzip();
        self.call(move |store| {
            Box::pin(async move {
                store
                    .write_schedule(
                        previous.as_ref(),
                        next.as_ref(),
                        writes,
                        notice_proc.as_ref().zip(notice_entry),
                    )
                    .await
            })
        })
        .await
    }

    pub(crate) async fn replace_declared_schedules(
        &self,
        session: SessionId,
        changes: &[(Option<StoredSchedule>, Option<StoredSchedule>)],
    ) -> Result<()> {
        let changes = changes.to_vec();
        self.call(move |store| {
            Box::pin(async move { store.replace_declared_schedules(session, &changes).await })
        })
        .await
    }

    pub(crate) async fn scheduled_dispatch_status(
        &self,
        session: SessionId,
        id: DispatchId,
    ) -> Result<Option<ScheduleRunStatus>> {
        self.call(move |store| {
            Box::pin(async move { store.scheduled_dispatch_status(session, id).await })
        })
        .await
    }

    pub(crate) async fn load_workspaces(&self) -> Result<Vec<WorkspaceRegistration>> {
        self.call(move |store| Box::pin(async move { store.load_workspaces() }))
            .await
    }

    pub(crate) async fn write_workspaces(
        &self,
        workspaces: &[WorkspaceRegistration],
    ) -> Result<()> {
        let workspaces = workspaces.to_vec();
        self.call(move |store| Box::pin(async move { store.write_workspaces(&workspaces) }))
            .await
    }

    pub(crate) async fn load_session_index(&self) -> Result<Vec<SessionId>> {
        self.call(move |store| Box::pin(async move { store.load_session_index().await }))
            .await
    }

    pub(crate) async fn load_kernel(&self, host: HostId) -> Result<Kernel> {
        self.call(move |store| Box::pin(async move { store.load_kernel(host).await }))
            .await
    }

    pub(crate) async fn write_session(&self, session: &SessionRecord) -> Result<()> {
        let session = session.clone();
        self.call(move |store| Box::pin(async move { store.write_session(&session).await }))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn enroll_test_foreign_session(&self, session: SessionId) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move { store.enroll_test_foreign_session(session).await })
        })
        .await
    }

    pub(crate) async fn write_session_procs(
        &self,
        session: SessionId,
        ops: Vec<WriteOp>,
    ) -> Result<u64> {
        self.call(move |store| {
            Box::pin(async move { store.write_session_procs(session, ops).await })
        })
        .await
    }

    pub(crate) async fn write_scene(
        &self,
        proc: &ProcRecord,
        title: String,
        packet: String,
    ) -> Result<String> {
        let proc = proc.clone();
        self.call(move |store| {
            Box::pin(async move { store.write_scene(&proc, title, packet).await })
        })
        .await
    }

    pub(crate) async fn scene_record(
        &self,
        session: SessionId,
        id: &str,
    ) -> Result<Option<(Cursor, HostScene)>> {
        let id = id.to_owned();
        self.call(move |store| Box::pin(async move { store.scene_record(session, &id).await }))
            .await
    }

    pub(crate) fn binding_path(&self, proc: ProcId) -> PathBuf {
        self.bindings.join(proc.to_string())
    }

    pub(crate) async fn artifact_replica_sessions(&self) -> Result<Vec<SessionId>> {
        self.call(|store| Box::pin(async { Ok(store.artifact_replica_sessions()) }))
            .await
    }

    pub(crate) async fn hub_sessions(&self) -> Result<Vec<(SessionId, bool)>> {
        self.call(|store| Box::pin(async { Ok(store.hub_sessions().collect()) }))
            .await
    }

    pub(crate) async fn refresh_hub_session(
        &self,
        session: SessionId,
        replica: bool,
    ) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move { store.prepare_hub_session_refresh(session, replica)?.await })
        })
        .await
    }

    pub(crate) async fn can_read_session(&self, session: SessionId) -> bool {
        self.call(move |store| Box::pin(async move { Ok(store.can_read_session(session).await) }))
            .await
            .unwrap_or(false)
    }

    pub(crate) async fn maintain_memory(&self, now_ms: u64) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move {
                store.maintain_memory(now_ms).await;
                Ok(())
            })
        })
        .await
    }

    pub(crate) async fn retry_pending_rosters(&self, now_ms: u64) -> Result<()> {
        self.call(move |store| {
            Box::pin(async move {
                store.retry_pending_rosters(now_ms).await;
                Ok(())
            })
        })
        .await
    }

    pub(crate) async fn maintain_dispatch(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        let mut owned = dispatch.clone();
        let (result, updated) = self
            .call(move |store| {
                Box::pin(async move {
                    let result = store.maintain_dispatch(&mut owned).await;
                    Ok((result, owned))
                })
            })
            .await?;
        *dispatch = updated;
        result
    }

    pub(crate) async fn check_dispatch_start(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        let mut owned = dispatch.clone();
        let (result, updated) = self
            .call(move |store| {
                Box::pin(async move {
                    let result = store.check_dispatch_start(&mut owned).await;
                    Ok((result, owned))
                })
            })
            .await?;
        *dispatch = updated;
        result
    }
}

impl SessionStoreHandle {
    pub(crate) async fn reconcile_dispatch(&self, proc: &ProcRecord) -> Result<()> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.reconcile_dispatch(&proc).await }))
            .await
    }

    pub(crate) async fn scan_delivery_queue(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
    ) -> Result<ScanPage> {
        let prefix = prefix.to_vec();
        let after = after.map(<[u8]>::to_vec);
        self.call(move |store| {
            Box::pin(async move { store.scan_delivery_queue(&prefix, after.as_deref()).await })
        })
        .await
    }

    pub(crate) async fn entries(&self, proc: &ProcRecord, after: Option<u64>) -> Result<EntryPage> {
        let proc = proc.clone();
        self.call(move |store| Box::pin(async move { store.entries(&proc, after).await }))
            .await
    }

    pub(crate) async fn schedules(&self) -> Result<Vec<StoredSchedule>> {
        self.call(move |store| Box::pin(async move { store.schedules().await }))
            .await
    }

    pub(crate) async fn recover_procs(&self) -> Result<(SessionRecord, SessionProcs, u64)> {
        self.call(move |store| Box::pin(async move { store.recover_procs().await }))
            .await
    }

    /// The fence is an owned, nonblocking check of the caller's generation
    /// and eligible instances. Acknowledged exits survive a later batch error.
    pub(crate) async fn consume_session_inbox(
        &self,
        checkout_generation: Option<u64>,
        eligible: &BTreeSet<ProcInstance>,
        current: impl Fn() -> bool + Send + 'static,
        exits: &mut Vec<RemoteExitProjection>,
    ) -> Result<()> {
        let eligible = eligible.clone();
        let (result, committed) = self
            .call(move |store| {
                Box::pin(async move {
                    let mut committed = Vec::new();
                    let result = store
                        .consume_session_inbox(
                            checkout_generation,
                            &eligible,
                            async || current(),
                            &mut committed,
                        )
                        .await;
                    Ok((result, committed))
                })
            })
            .await?;
        exits.extend(committed);
        result
    }
}

impl ExecReplicasHandle {
    pub(crate) async fn publish_exec_exit(
        &self,
        exit: ExecExit,
        payload: bytes::Bytes,
    ) -> Result<()> {
        self.call(move |replicas| {
            Box::pin(async move {
                let replicas = replicas.ok_or(GateError::Unauthorized)?;
                replicas.publish_exec_exit(exit, payload).await
            })
        })
        .await
    }

    pub(crate) async fn observe_exec_origin(
        &self,
        target: ExecTarget,
        claimed: ExecAuthority,
    ) -> Result<ExecOrigin> {
        self.call(move |replicas| {
            Box::pin(async move {
                let replicas = replicas.ok_or(GateError::Unauthorized)?;
                replicas.observe_exec_origin(target, claimed).await
            })
        })
        .await
    }
}
