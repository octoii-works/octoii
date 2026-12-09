//! Fenced dispatch reservations, entries and delivery records.
use super::{
    mailbox::{MailboxDispatch, stage_mailbox_consume},
    *,
};
use octoii_core::{EntryId, EntryKey, ProviderBinding, RunId};

const CONTEXT_BYTES: usize = 16 * 1024;

fn context_excerpt(text: &str, limit: usize) -> String {
    text[..text.floor_char_boundary(text.len().min(limit))].to_owned()
}

impl StateStore {
    pub(crate) async fn dispatch_outcome(
        &self,
        proc: &ProcRecord,
        dispatch: DispatchId,
    ) -> Result<Option<NoticeKind>> {
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        let wire = view
            .get(&StoreKey::Dispatch(dispatch.0).encode())
            .await?
            .ok_or_else(|| invalid_store("missing Proc dispatch reservation"))?;
        let record: DispatchRecord = decode(&wire)?;
        if record.owner != proc.instance() {
            return Err(invalid_store(
                "dispatch outcome belongs to a different Proc instance",
            ));
        }
        Ok(record.status)
    }

    pub(crate) async fn reserve_dispatch(
        &self,
        proc: &ProcRecord,
        prompt: &str,
        mailbox: Option<&MailboxDispatch>,
        checkout_generation: u64,
        artifacts: &[(String, Bytes)],
    ) -> Result<PendingDispatch> {
        if let Some(mailbox) = mailbox {
            mailbox.validate(proc.session_id, proc.instance())?;
        }
        let id = mailbox.map_or_else(|| DispatchId(rand::random()), |batch| batch.id);
        let volume = Volume::Session(proc.session_id.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let mut orchestration = if let Some(mailbox) = mailbox {
            let mut batch = self.volumes.orchestration_batch(proc.session_id.0, &view)?;
            let consumed_ms = self.volumes.lease_time(&lease).await?.physical_ms;
            stage_mailbox_consume(&mut batch, proc.instance(), &mailbox.envelopes, consumed_ms)
                .await?;
            Some(batch)
        } else {
            None
        };
        let approved_until = if mailbox.is_some_and(MailboxDispatch::is_approval) {
            match self
                .verify_approved_dispatch(id, prompt, proc, checkout_generation, &lease, &view)
                .await
            {
                Ok(Some(deadline)) => Some(deadline),
                Ok(None) => return Err(invalid_store("approval wake has no decision")),
                Err(error @ DaemonError::Gate(octoii_core::GateError::Expired)) => {
                    let writes =
                        approvals::settlement(&view, id, proc, NoticeKind::Expired).await?;
                    self.volumes
                        .commit_orchestration(
                            &lease,
                            orchestration
                                .take()
                                .expect("approved dispatch has a mailbox batch"),
                            writes,
                        )
                        .await?;
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let record = DispatchRecord {
            owner: proc.instance(),
            digest: *blake3::hash(prompt.as_bytes()).as_bytes(),
            epoch: lease.epoch,
            status: None,
            objective: context_excerpt(prompt, CONTEXT_BYTES / 4),
            prior_taint: proc
                .provider_binding
                .as_ref()
                .is_some_and(|binding| binding.tainted),
        };
        let dispatch = StoreKey::Dispatch(id.0).encode();
        let pending = pending_key(proc.id);
        let mut writes = vec![
            WriteOp::ExpectAbsent {
                key: dispatch.clone(),
            },
            WriteOp::ExpectAbsent {
                key: pending.clone(),
            },
            put(dispatch, &record)?,
            put_typed(pending, records::PENDING_DISPATCH, &id)?,
        ];
        let mut staged = std::collections::BTreeMap::new();
        let mut attachments = Vec::with_capacity(artifacts.len());
        for (name, bytes) in artifacts {
            let digest = *blake3::hash(bytes).as_bytes();
            let pointer = if let Some(&pointer) = staged.get(&digest) {
                pointer
            } else {
                let pointer = if let Some(manifest) = self
                    .artifact_manifest(proc.session_id, digest, false)
                    .await?
                {
                    self.cache_artifact(manifest.pointer, bytes)?;
                    manifest.pointer
                } else {
                    self.stage_artifact(proc, bytes, name.clone(), &mut writes)?
                        .content
                };
                staged.insert(digest, pointer);
                pointer
            };
            attachments.push(octoii_core::ArtifactLink {
                session_id: proc.session_id,
                title: name.clone(),
                content: pointer,
            });
        }
        if (!prompt.is_empty() || !attachments.is_empty())
            && !mailbox.is_some_and(MailboxDispatch::is_approval)
        {
            let input = ProcEntry {
                key: EntryKey {
                    run_id: RunId(hex::encode(id.0)),
                    entry_id: EntryId("input".into()),
                },
                dispatch_id: Some(id),
                revision: 1,
                timestamp_ms: Some(self.clock.now_ms()),
                body: EntryBody::Message {
                    role: MessageRole::User,
                    markdown: prompt.to_owned(),
                    attachments,
                },
            };
            self.append_entries(proc, Some(id), &[input], &view, &mut writes)
                .await?;
        }
        if let Some(binding) = &proc.provider_binding {
            let mut next = proc.clone();
            next.provider_binding = Some(ProviderBinding {
                tainted: true,
                ..binding.clone()
            });
            writes.push(put_typed(
                StoreKey::Proc(proc.id.0).encode(),
                records::PROC,
                &next,
            )?);
        }
        if let Some(batch) = orchestration {
            self.volumes
                .commit_orchestration(&lease, batch, writes)
                .await?;
        } else {
            self.volumes
                .commit(volume, &lease, Some(view.cursor()), writes)
                .await?;
        }
        Ok(PendingDispatch {
            id,
            lease,
            approved_until,
        })
    }

    pub(crate) async fn maintain_dispatch(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        let trusted_time = match self.volumes.lease_time(&dispatch.lease).await {
            Ok(now) => now,
            Err(StoreError::EpochFenced(FenceState::Held {
                holder,
                epoch,
                expires_hlc,
            })) if dispatch.lease.epoch == epoch && dispatch.lease.holder == holder => {
                // Another Proc under the same Session renewed the live lease.
                dispatch.lease.expires_hlc = expires_hlc;
                self.volumes.lease_time(&dispatch.lease).await?
            }
            Err(error) => return Err(error.into()),
        };
        if dispatch.lease.expires_hlc.physical_ms <= trusted_time.physical_ms.saturating_add(9_000)
        {
            dispatch.lease = self.volumes.renew_lease(&dispatch.lease, LEASE_MS).await?;
        }
        Ok(())
    }

    pub(crate) async fn check_dispatch_start(&self, dispatch: &mut PendingDispatch) -> Result<()> {
        if let Some(deadline) = dispatch.approved_until {
            self.maintain_dispatch(dispatch).await?;
            if self.volumes.lease_time(&dispatch.lease).await?.physical_ms >= deadline {
                return Err(octoii_core::GateError::Expired.into());
            }
        }
        Ok(())
    }

    pub(crate) async fn finish_dispatch(
        &self,
        proc: &ProcRecord,
        dispatch: &PendingDispatch,
        status: NoticeKind,
        entries: &[ProcEntry],
    ) -> Result<Option<ProviderBinding>> {
        let volume = Volume::Session(proc.session_id.0);
        if status == NoticeKind::Expired {
            let mut expired = dispatch.clone();
            expired.lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
            let view = self.volumes.open_view(volume).await?;
            return self
                .close_dispatch(proc, &expired, status, entries, &view)
                .await;
        }
        let view = self.volumes.open_view(volume).await?;
        self.close_dispatch(proc, dispatch, status, entries, &view)
            .await
    }

    pub(crate) async fn reconcile_dispatch(&self, proc: &ProcRecord) -> Result<()> {
        reconcile_dispatch(&self.volumes, proc).await
    }

    async fn close_dispatch(
        &self,
        proc: &ProcRecord,
        dispatch: &PendingDispatch,
        status: NoticeKind,
        entries: &[ProcEntry],
        view: &impl ReadView,
    ) -> Result<Option<ProviderBinding>> {
        let (record, mut writes) = prepare_dispatch_close(view, proc, dispatch, status).await?;
        let mut entries_end = None;
        if !entries.is_empty() {
            let mut last_seq = self
                .append_entries(proc, Some(dispatch.id), entries, view, &mut writes)
                .await?;
            entries_end = Some(last_seq);
            if proc.driver == DriverKind::Builtin && status == NoticeKind::Completed {
                let answer = entries
                    .iter()
                    .rev()
                    .find_map(|item| match &item.body {
                        EntryBody::Message {
                            role: MessageRole::Assistant,
                            markdown,
                            ..
                        } => Some(markdown.as_str()),
                        _ => None,
                    })
                    .unwrap_or_default();
                let previous = self.builtin_context(proc).await?.unwrap_or_default();
                let mut context = [previous.as_str(), answer]
                    .into_iter()
                    .filter(|piece| !piece.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if context.len() > CONTEXT_BYTES {
                    context = context_excerpt(answer, CONTEXT_BYTES);
                    let checkpoint = Self::checkpoint(context.clone(), last_seq, Some(dispatch.id));
                    last_seq = last_seq
                        .checked_add(1)
                        .ok_or_else(|| invalid_store("Proc log sequence exhausted"))?;
                    writes.push(put_typed(
                        StoreKey::Log {
                            proc: proc.id.0,
                            seq: last_seq,
                        }
                        .encode(),
                        records::PROC_ENTRY,
                        &checkpoint,
                    )?);
                    entries_end = Some(last_seq);
                }
                writes.extend(
                    self.volumes
                        .builtin_completion_ops(view, proc.id.0, last_seq, Bytes::from(context))
                        .await?,
                );
            }
        }
        let binding = closed_dispatch_binding(proc, &record, status, entries_end);
        write_closed_binding(proc, binding.as_ref(), &mut writes)?;
        self.volumes
            .commit(
                Volume::Session(proc.session_id.0),
                &dispatch.lease,
                Some(view.cursor()),
                writes,
            )
            .await?;
        let hot_tail = u64::from(StoreKey::log_archive_policy().hot_tail_keys);
        if entries_end.is_some_and(|last_seq| last_seq > hot_tail)
            && let Err(error) = self
                .volumes
                .seal_entries(proc.session_id.0, proc.id.0, &dispatch.lease)
                .await
        {
            // Dispatch completion already committed. Later runs can retry sealing.
            tracing::warn!(proc = %proc.id, %error, "could not seal the Proc entries");
        }
        Ok(binding)
    }

    pub(super) async fn append_entries(
        &self,
        proc: &ProcRecord,
        id: Option<DispatchId>,
        entries: &[ProcEntry],
        view: &impl ReadView,
        writes: &mut Vec<WriteOp>,
    ) -> Result<u64> {
        let mut seq = Self::log_tail(proc, view).await?;
        let committed_ms = self.clock.now_ms();
        for item in entries {
            if item.dispatch_id != id {
                return Err(invalid_store("entry belongs to another dispatch"));
            }
            seq = seq
                .checked_add(1)
                .ok_or_else(|| invalid_store("Proc log sequence exhausted"))?;
            let key = StoreKey::Log {
                proc: proc.id.0,
                seq,
            }
            .encode();
            let mut item = item.clone();
            if matches!(item.body, EntryBody::Message { .. }) {
                item.timestamp_ms.get_or_insert(committed_ms);
            }
            if let EntryBody::Action(octoii_core::ProcAction::Command {
                output_tail: Some(output),
                ..
            }) = &mut item.body
            {
                let start = output.len() - octoii_core::command_output_tail(output).len();
                output.drain(..start);
            }
            let encoded = records::PROC_ENTRY.encode(&item)?;
            // Composer inputs are already bounded. Keep their links explicit even
            // when the caption would otherwise trigger transcript artifact spill.
            let attached = matches!(&item.body, EntryBody::Message { attachments, .. } if !attachments.is_empty());
            if attached || encoded.len() <= super::artifacts::INLINE_ENTRY_BYTES {
                writes.push(WriteOp::Put {
                    key,
                    value: encoded.into(),
                    blobs: Vec::new(),
                });
            } else {
                let content = serde_json::to_string(&item).map_err(host_error)?;
                let title = super::artifacts::artifact_title("Proc entry", &content);
                let artifact = self.stage_artifact(proc, content.as_bytes(), title, writes)?;
                let mut summary = item;
                summary.revision = summary
                    .revision
                    .checked_add(1)
                    .ok_or_else(|| invalid_store("Proc entry revision exhausted"))?;
                summary.body = EntryBody::Artifact(artifact);
                writes.push(put_typed(key, records::PROC_ENTRY, &summary)?);
            }
        }
        Ok(seq)
    }

    async fn log_tail(proc: &ProcRecord, view: &impl ReadView) -> Result<u64> {
        let prefix = StoreKey::log_prefix(proc.id.0);
        let tail = view.scan_prefix(&prefix, ScanOrder::Desc, None, 1).await?;
        if let Some(blob) = tail.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        Ok(match tail.entries.first() {
            Some((key, _)) => match StoreKey::decode(key) {
                Some(StoreKey::Log { proc: id, seq }) if id == proc.id.0 => seq,
                _ => return Err(invalid_store("invalid Proc entries tail")),
            },
            None => 0,
        })
    }

    fn checkpoint(
        summary: String,
        covers_up_to_seq: u64,
        dispatch: Option<DispatchId>,
    ) -> ProcEntry {
        let run = dispatch.unwrap_or_else(|| DispatchId(rand::random()));
        ProcEntry {
            key: EntryKey {
                run_id: RunId(hex::encode(run.0)),
                entry_id: EntryId("checkpoint".into()),
            },
            dispatch_id: dispatch,
            revision: 1,
            timestamp_ms: None,
            body: EntryBody::Checkpoint {
                summary,
                covers_up_to_seq,
            },
        }
    }

    pub(crate) async fn reset_context(
        &self,
        proc: &ProcRecord,
        summary: String,
    ) -> Result<ProviderBinding> {
        let volume = Volume::Session(proc.session_id.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let tail = Self::log_tail(proc, &view).await?;
        let seq = tail
            .checked_add(1)
            .ok_or_else(|| invalid_store("Proc log sequence exhausted"))?;
        let binding = ProviderBinding {
            driver: proc.driver.clone(),
            native_session_id: None,
            last_clean_seq: seq,
            tainted: false,
        };
        let mut next = proc.clone();
        next.provider_binding = Some(binding.clone());
        let entry = Self::checkpoint(summary.clone(), tail, None);
        let mut writes = vec![
            put_typed(
                StoreKey::Log {
                    proc: proc.id.0,
                    seq,
                }
                .encode(),
                records::PROC_ENTRY,
                &entry,
            )?,
            put_typed(StoreKey::Proc(proc.id.0).encode(), records::PROC, &next)?,
        ];
        if proc.driver == DriverKind::Builtin {
            writes.extend(
                self.volumes
                    .builtin_completion_ops(&view, proc.id.0, seq, Bytes::from(summary))
                    .await?,
            );
        }
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        Ok(binding)
    }

    pub(crate) async fn can_read_session(&self, session: SessionId) -> bool {
        self.volumes
            .open_view(Volume::Session(session.0))
            .await
            .is_ok()
    }

    pub(crate) async fn builtin_context(&self, proc: &ProcRecord) -> Result<Option<String>> {
        self.volumes
            .builtin_context(proc.session_id.0, proc.id.0)
            .await?
            .map(|bytes| String::from_utf8(bytes.to_vec()).map_err(host_error))
            .transpose()
    }

    pub(crate) async fn builtin_context_at(
        &self,
        proc: &ProcRecord,
        anchor: Option<u64>,
    ) -> Result<Option<String>> {
        let clean = proc
            .provider_binding
            .as_ref()
            .map_or(0, |binding| binding.last_clean_seq);
        let anchor = anchor.unwrap_or(clean);
        if anchor > clean {
            return Err(octoii_core::GateError::InvalidRequest(
                "continuation anchor is beyond the last clean entry".into(),
            )
            .into());
        }
        self.volumes
            .builtin_context_at(proc.session_id.0, proc.id.0, anchor)
            .await?
            .map(|bytes| String::from_utf8(bytes.to_vec()).map_err(host_error))
            .transpose()
    }

    /// Packs the last clean objective, conclusion and optional references.
    pub(crate) async fn provider_handoff(
        &self,
        proc: &ProcRecord,
        at_seq: Option<u64>,
        include_artifacts: bool,
    ) -> Result<Option<String>> {
        let clean = proc
            .provider_binding
            .as_ref()
            .map_or(0, |binding| binding.last_clean_seq);
        let anchor = at_seq.unwrap_or(clean);
        if anchor > clean {
            return Err(octoii_core::GateError::InvalidRequest(
                "continuation anchor is beyond the last clean entry".into(),
            )
            .into());
        }
        if anchor == 0 {
            return Ok(None);
        }
        let view = self
            .volumes
            .open_view(Volume::Session(proc.session_id.0))
            .await?;
        let after = anchor.checked_add(1).map(|seq| {
            StoreKey::Log {
                proc: proc.id.0,
                seq,
            }
            .encode()
        });
        let page = view
            .scan_prefix(
                &StoreKey::log_prefix(proc.id.0),
                ScanOrder::Desc,
                after.as_deref(),
                64,
            )
            .await?;
        if let Some(blob) = page.cold_gap {
            return Err(StoreError::ColdSegmentUnavailable { blob }.into());
        }
        let mut conclusion = None;
        let mut dispatch = None;
        let mut references = Vec::new();
        for (key, wire) in page.entries {
            let Some(StoreKey::Log { proc: owner, seq }) = StoreKey::decode(&key) else {
                return Err(invalid_store("invalid handoff entry key"));
            };
            if owner != proc.id.0 || seq > anchor {
                return Err(invalid_store("handoff entry is outside its clean anchor"));
            }
            let entry = records::PROC_ENTRY.decode(&wire)?;
            match entry.body {
                EntryBody::Checkpoint { summary, .. } => {
                    if conclusion.is_none() && !summary.is_empty() {
                        conclusion = Some(context_excerpt(&summary, CONTEXT_BYTES / 2));
                        dispatch = entry.dispatch_id;
                    }
                    if entry.dispatch_id.is_none() {
                        break;
                    }
                }
                EntryBody::Message {
                    role: MessageRole::Assistant,
                    markdown,
                    ..
                } if conclusion.is_none() => {
                    conclusion = Some(context_excerpt(&markdown, CONTEXT_BYTES / 2));
                    dispatch = entry.dispatch_id;
                }
                EntryBody::Artifact(artifact) if include_artifacts && references.len() < 8 => {
                    references.push(format!(
                        "{}/artifact:{}",
                        artifact.content.origin,
                        hex::encode(artifact.content.digest)
                    ));
                }
                _ => {}
            }
        }
        let mut context = Vec::new();
        if let Some(id) = dispatch
            && let Some(wire) = view.get(&StoreKey::Dispatch(id.0).encode()).await?
        {
            let row: DispatchRecord = decode(&wire)?;
            if row.owner == proc.instance() && row.status == Some(NoticeKind::Completed) {
                context.push(format!("Previous objective\n{}", row.objective));
            }
        }
        if let Some(conclusion) = conclusion {
            context.push(format!("Previous conclusion:\n{conclusion}"));
        }
        if !references.is_empty() {
            context.push(format!("Recorded references:\n{}", references.join("\n")));
        }
        Ok((!context.is_empty()).then(|| context_excerpt(&context.join("\n\n"), CONTEXT_BYTES)))
    }

    pub(crate) async fn rewind_builtin(&self, proc: &ProcRecord, checkpoint: u64) -> Result<()> {
        let lease = self
            .volumes
            .acquire_lease(Volume::Session(proc.session_id.0), LEASE_MS)
            .await?;
        self.volumes
            .rewind_builtin(proc.session_id.0, proc.id.0, checkpoint, &lease)
            .await?;
        Ok(())
    }

    pub(crate) async fn entries(&self, proc: &ProcRecord, after: Option<u64>) -> Result<EntryPage> {
        read_entries(&self.volumes, proc, after).await
    }
}

async fn prepare_dispatch_close(
    view: &impl ReadView,
    proc: &ProcRecord,
    dispatch: &PendingDispatch,
    status: NoticeKind,
) -> Result<(DispatchRecord, Vec<WriteOp>)> {
    let key = StoreKey::Dispatch(dispatch.id.0).encode();
    let pending = pending_key(proc.id);
    let wire = view
        .get(&key)
        .await?
        .ok_or_else(|| invalid_store("missing Proc dispatch reservation"))?;
    let mut record: DispatchRecord = decode(&wire)?;
    if record.owner != proc.instance()
        || record.status.is_some()
        || (record.epoch != dispatch.lease.epoch
            && !matches!(status, NoticeKind::Unknown | NoticeKind::Expired))
    {
        return Err(invalid_store(
            "Proc dispatch reservation does not authorize this outcome",
        ));
    }
    record.status = Some(status);
    let mut writes = vec![
        WriteOp::ExpectHash {
            key: pending.clone(),
            blake3: *blake3::hash(&records::PENDING_DISPATCH.encode(&dispatch.id)?).as_bytes(),
        },
        WriteOp::ExpectHash {
            key: key.clone(),
            blake3: *blake3::hash(&wire).as_bytes(),
        },
        WriteOp::Delete { key: pending },
        put(key, &record)?,
    ];
    writes.extend(approvals::settlement(view, dispatch.id, proc, status).await?);
    Ok((record, writes))
}

fn closed_dispatch_binding(
    proc: &ProcRecord,
    record: &DispatchRecord,
    status: NoticeKind,
    entries_end: Option<u64>,
) -> Option<ProviderBinding> {
    proc.provider_binding.clone().map(|mut binding| {
        match (status, entries_end) {
            (NoticeKind::Completed, Some(seq)) => {
                binding.last_clean_seq = seq;
                binding.tainted = false;
            }
            (NoticeKind::Expired, _) => binding.tainted = record.prior_taint,
            (NoticeKind::Cancelled, _)
                if matches!(proc.driver, DriverKind::Builtin | DriverKind::Direct { .. }) =>
            {
                // Keep the previous clean checkpoint for handoffs while
                // recording the cancellation in the transcript.
                binding.tainted = record.prior_taint;
            }
            _ => binding.tainted = true,
        }
        binding
    })
}

fn write_closed_binding(
    proc: &ProcRecord,
    binding: Option<&ProviderBinding>,
    writes: &mut Vec<WriteOp>,
) -> Result<()> {
    if let Some(binding) = binding {
        let mut next = proc.clone();
        next.provider_binding = Some(binding.clone());
        writes.push(put_typed(
            StoreKey::Proc(proc.id.0).encode(),
            records::PROC,
            &next,
        )?);
    }
    Ok(())
}

async fn reconcile_dispatch(
    volumes: &octoii_storage::OctoiiStore<octoii_storage::native::NativeVolumeStore>,
    proc: &ProcRecord,
) -> Result<()> {
    let volume = Volume::Session(proc.session_id.0);
    let view = volumes.open_view(volume).await?;
    let Some(id) = view.get(&pending_key(proc.id)).await? else {
        return Ok(());
    };
    let lease = volumes.acquire_lease(volume, LEASE_MS).await?;
    let dispatch = PendingDispatch {
        id: records::PENDING_DISPATCH.decode(&id)?,
        lease,
        approved_until: None,
    };
    let view = volumes.open_view(volume).await?;
    // The same exact pending dispatch must still exist. Another worker can
    // complete it while the lease acquisition is awaiting the Hub.
    let (record, mut writes) =
        prepare_dispatch_close(&view, proc, &dispatch, NoticeKind::Unknown).await?;
    let binding = closed_dispatch_binding(proc, &record, NoticeKind::Unknown, None);
    write_closed_binding(proc, binding.as_ref(), &mut writes)?;
    volumes
        .commit(volume, &dispatch.lease, Some(view.cursor()), writes)
        .await?;
    Ok(())
}

impl super::SessionStore {
    pub(crate) async fn reconcile_dispatch(&self, proc: &ProcRecord) -> Result<()> {
        if proc.session_id != self.session {
            return Err(octoii_core::GateError::UnknownSession.into());
        }
        reconcile_dispatch(&self.volumes, proc).await
    }

    pub(crate) async fn entries(&self, proc: &ProcRecord, after: Option<u64>) -> Result<EntryPage> {
        if proc.session_id != self.session {
            return Err(octoii_core::GateError::UnknownSession.into());
        }
        read_entries(&self.volumes, proc, after).await
    }
}

async fn read_entries(
    volumes: &octoii_storage::OctoiiStore<octoii_storage::native::NativeVolumeStore>,
    proc: &ProcRecord,
    after: Option<u64>,
) -> Result<EntryPage> {
    if !proc.driver.has_entries() {
        return Ok(EntryPage {
            entries: Vec::new(),
            next_after: None,
            cold_gap: false,
        });
    }
    let view = volumes
        .open_view(Volume::Session(proc.session_id.0))
        .await?;
    let prefix = StoreKey::log_prefix(proc.id.0);
    let after = after.map(|seq| {
        StoreKey::Log {
            proc: proc.id.0,
            seq,
        }
        .encode()
    });
    let page = view
        .scan_prefix(&prefix, ScanOrder::Asc, after.as_deref(), 16)
        .await?;
    let entries = page
        .entries
        .into_iter()
        .map(|(key, value)| {
            let Some(StoreKey::Log { proc: id, seq }) = StoreKey::decode(&key) else {
                return Err(invalid_store("invalid Proc entry key"));
            };
            if id != proc.id.0 {
                return Err(invalid_store("entry key belongs to another Proc"));
            }
            Ok((seq, records::PROC_ENTRY.decode(&value)?))
        })
        .collect::<Result<Vec<_>>>()?;
    let cold_gap = page.cold_gap.is_some();
    let next_after = if page.next_cursor.is_some() || cold_gap {
        entries.last().map(|(seq, _)| *seq)
    } else {
        None
    };
    Ok(EntryPage {
        entries,
        next_after,
        cold_gap,
    })
}
