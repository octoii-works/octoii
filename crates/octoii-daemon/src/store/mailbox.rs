//! Durable mailbox operations on the Session writer. Tool admission assigns senders.

use std::num::NonZeroU64;

use octoii_core::{
    ArtifactLink, EnvelopeKind, EnvelopeSender, GateError, MAX_MAILBOX_ARTIFACTS,
    MAX_MAILBOX_BODY_BYTES, MailboxEnvelope, SystemEvent, truncate_mailbox_body,
};
use octoii_storage::{
    MAX_MAILBOX_PENDING, MailboxAppend, MailboxRecord, OrchestrationBatch, WorktreeLease,
};

use super::{artifacts::StoredArtifact, *};

pub(crate) struct MailboxInput {
    pub(crate) from: EnvelopeSender,
    pub(crate) kind: EnvelopeKind,
    pub(crate) body: String,
    pub(crate) artifacts: Vec<ArtifactLink>,
    pub(crate) correlation: Option<String>,
    pub(crate) created_ms: u64,
    pub(crate) effect: Option<[u8; 32]>,
}

pub(crate) enum MailboxWorktreeMutation {
    Put {
        previous: Option<WorktreeLease>,
        next: WorktreeLease,
    },
}

#[derive(Clone)]
pub(crate) struct MailboxDispatch {
    pub(crate) id: DispatchId,
    pub(crate) envelopes: Vec<MailboxEnvelope>,
}

impl MailboxDispatch {
    pub(crate) fn new(
        session: SessionId,
        target: ProcInstance,
        envelopes: Vec<MailboxEnvelope>,
    ) -> Result<Self> {
        let id = Self::id_for(session, target, &envelopes)?;
        Ok(Self { id, envelopes })
    }

    pub(super) fn validate(&self, session: SessionId, target: ProcInstance) -> Result<()> {
        if Self::id_for(session, target, &self.envelopes)? != self.id {
            return Err(invalid_store(
                "mailbox dispatch identity does not match its rows",
            ));
        }
        Ok(())
    }

    fn id_for(
        session: SessionId,
        target: ProcInstance,
        envelopes: &[MailboxEnvelope],
    ) -> Result<DispatchId> {
        positive_generation(target)?;
        if envelopes.is_empty() || envelopes.len() > MAX_MAILBOX_PENDING {
            return Err(invalid_store("invalid mailbox dispatch batch size"));
        }
        let mut id = None;
        let mut last = 0;
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/mailbox-dispatch");
        hash.update(&session.0);
        hash.update(&target.proc_id.0);
        hash.update(&target.instance_gen.to_be_bytes());
        for envelope in envelopes {
            if envelope.to != target.proc_id
                || envelope.seq <= last
                || envelope.consumed_ms.is_some()
            {
                return Err(invalid_store(
                    "mailbox dispatch contains a foreign, unordered or consumed row",
                ));
            }
            envelope.validate_for_session(session).map_err(host_error)?;
            last = envelope.seq;
            hash.update(&envelope.seq.to_be_bytes());
            if let Some(dedicated) = dedicated_dispatch(envelope)? {
                if envelopes.len() != 1 {
                    return Err(invalid_store(
                        "approved or scheduled mailbox input requires its own turn",
                    ));
                }
                id = Some(dedicated);
            }
        }
        let id = id.unwrap_or_else(|| {
            let digest = hash.finalize();
            DispatchId(
                *digest
                    .as_bytes()
                    .first_chunk::<16>()
                    .expect("fixed dispatch digest width"),
            )
        });
        Ok(id)
    }

    pub(super) fn is_approval(&self) -> bool {
        matches!(self.envelopes.as_slice(), [row] if wakeup_source(row) == Some("approval"))
    }
}

fn wakeup_source(envelope: &MailboxEnvelope) -> Option<&str> {
    match (&envelope.from, &envelope.kind) {
        (
            EnvelopeSender::System,
            EnvelopeKind::System {
                event: SystemEvent::Wakeup { source },
            },
        ) => Some(source),
        _ => None,
    }
}

fn dedicated_dispatch(envelope: &MailboxEnvelope) -> Result<Option<DispatchId>> {
    if matches!(envelope.kind, EnvelopeKind::Message)
        && let Some(id) = envelope
            .correlation
            .as_deref()
            .and_then(|value| value.strip_prefix("dispatch/"))
    {
        return Ok(Some(DispatchId(correlation_id(id)?)));
    }
    match wakeup_source(envelope) {
        Some("approval") => {
            let correlation = envelope
                .correlation
                .as_deref()
                .ok_or_else(|| invalid_store("missing approval mailbox correlation"))?;
            Ok(Some(DispatchId(correlation_id(correlation)?)))
        }
        Some("schedule") => {
            let (schedule, occurrence) = envelope
                .correlation
                .as_deref()
                .and_then(|value| value.split_once('/'))
                .ok_or_else(|| invalid_store("invalid scheduled mailbox correlation"))?;
            correlation_id(schedule)?;
            Ok(Some(DispatchId(correlation_id(occurrence)?)))
        }
        _ => Ok(None),
    }
}

fn correlation_id(value: &str) -> Result<[u8; 16]> {
    if value.len() != 32
        || !value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(invalid_store("invalid mailbox dispatch correlation"));
    }
    let mut id = [0; 16];
    hex::decode_to_slice(value, &mut id)
        .map_err(|_| invalid_store("invalid mailbox dispatch correlation"))?;
    Ok(id)
}

fn positive_generation(target: ProcInstance) -> Result<NonZeroU64> {
    NonZeroU64::new(target.instance_gen).ok_or_else(|| GateError::StaleInstance.into())
}

async fn exact_target(
    view: &impl ReadView,
    session: SessionId,
    target: ProcInstance,
) -> Result<ProcRecord> {
    let wire = view
        .get(&StoreKey::Proc(target.proc_id.0).encode())
        .await?
        .ok_or(GateError::UnknownProc)?;
    let proc = records::PROC.decode(&wire)?;
    if proc.session_id != session || proc.instance() != target {
        return Err(GateError::StaleInstance.into());
    }
    Ok(proc)
}

/// Stage a mailbox append on the same verified Session view as the caller's
/// ordinary mutations, including inbox acknowledgments and schedule anchors.
pub(super) async fn stage_mailbox<V: ReadView>(
    batch: &mut OrchestrationBatch<'_, V, MailboxEnvelope>,
    target: ProcInstance,
    input: MailboxInput,
) -> Result<MailboxAppend> {
    let session = SessionId(batch.session());
    let generation = positive_generation(target)?;
    let proc = exact_target(batch.view(), session, target).await?;
    if proc.state.is_terminal() {
        return Err(GateError::InvalidTransition.into());
    }
    let mut envelope = MailboxEnvelope {
        seq: 1,
        to: target.proc_id,
        from: input.from,
        kind: input.kind,
        correlation: input.correlation,
        body: input.body,
        artifacts: input.artifacts,
        created_ms: input.created_ms,
        consumed_ms: None,
    };
    envelope.validate_for_session(session).map_err(host_error)?;
    dedicated_dispatch(&envelope)?;
    Ok(batch
        .append_mailbox(target.proc_id.0, generation, input.effect, |seq| {
            envelope.seq = seq.get();
            Ok(envelope)
        })
        .await?)
}

pub(super) async fn stage_mailbox_consume<V: ReadView>(
    batch: &mut OrchestrationBatch<'_, V, MailboxEnvelope>,
    target: ProcInstance,
    envelopes: &[MailboxEnvelope],
    consumed_ms: u64,
) -> Result<()> {
    let session = SessionId(batch.session());
    let generation = positive_generation(target)?;
    exact_target(batch.view(), session, target).await?;
    if envelopes.len() > MAX_MAILBOX_PENDING {
        return Err(invalid_store("too many mailbox rows to consume"));
    }
    for envelope in envelopes {
        if envelope.to != target.proc_id || envelope.consumed_ms.is_some() {
            return Err(invalid_store(
                "mailbox row cannot be consumed for this Proc",
            ));
        }
        envelope.validate_for_session(session).map_err(host_error)?;
        let seq = NonZeroU64::new(envelope.seq)
            .ok_or_else(|| invalid_store("invalid mailbox sequence"))?;
        let consumed = MailboxEnvelope {
            consumed_ms: Some(consumed_ms.max(envelope.created_ms)),
            ..envelope.clone()
        };
        batch
            .consume_mailbox(
                target.proc_id.0,
                generation,
                seq,
                envelope.clone(),
                consumed,
            )
            .await?;
    }
    Ok(())
}

impl StateStore {
    /// Preserve full overflow bytes under the target Proc's Session manifest.
    pub(super) async fn externalize_mailbox_body<V: ReadView>(
        &self,
        batch: &OrchestrationBatch<'_, V, MailboxEnvelope>,
        target: ProcInstance,
        input: &mut MailboxInput,
        writes: &mut Vec<WriteOp>,
    ) -> Result<()> {
        if input.body.len() <= MAX_MAILBOX_BODY_BYTES {
            return Ok(());
        }
        if input.artifacts.len() >= MAX_MAILBOX_ARTIFACTS
            || input.body.len() > octoii_protocol::orchestration::MAX_SEND_BODY_BYTES
            || input.body.contains('\0')
        {
            return Err(GateError::InvalidRequest(
                "mailbox body exceeds its artifact budget".into(),
            )
            .into());
        }
        let proc = exact_target(batch.view(), SessionId(batch.session()), target).await?;
        let artifact = self
            .stage_mailbox_artifact(
                batch.view(),
                &proc,
                input.body.as_bytes(),
                "Full mailbox message",
                writes,
            )
            .await?;
        truncate_mailbox_body(&mut input.body);
        input.artifacts.push(artifact);
        Ok(())
    }

    async fn stage_mailbox_artifact(
        &self,
        view: &impl ReadView,
        proc: &ProcRecord,
        bytes: &[u8],
        title: &str,
        writes: &mut Vec<WriteOp>,
    ) -> Result<ArtifactLink> {
        let digest = *blake3::hash(bytes).as_bytes();
        let key = StoreKey::ArtifactManifest(digest).encode();
        let staged = writes.iter().find_map(|write| match write {
            WriteOp::Put {
                key: candidate,
                value,
                ..
            } if *candidate == key => Some(value.clone()),
            _ => None,
        });
        let wire = match staged {
            Some(wire) => Some(wire),
            None => view.get(&key).await?,
        };
        if let Some(wire) = wire {
            let manifest: StoredArtifact = decode(&wire)?;
            self.cache_artifact(manifest.pointer, bytes)?;
            return Ok(ArtifactLink {
                session_id: proc.session_id,
                title: title.into(),
                content: manifest.pointer,
            });
        }
        let link = self.stage_artifact(proc, bytes, title.into(), writes)?;
        writes.push(WriteOp::ExpectAbsent { key });
        Ok(link)
    }

    pub(crate) async fn append_mailbox(
        &self,
        session: SessionId,
        target: ProcInstance,
        input: MailboxInput,
        worktree: Option<MailboxWorktreeMutation>,
    ) -> Result<MailboxAppend> {
        self.append_mailbox_inner(session, target, input, worktree, None)
            .await
    }

    pub(crate) async fn append_mailbox_with_artifact(
        &self,
        session: SessionId,
        target: ProcInstance,
        input: MailboxInput,
        worktree: Option<MailboxWorktreeMutation>,
        patch: (SessionId, Bytes),
    ) -> Result<MailboxAppend> {
        self.append_mailbox_inner(session, target, input, worktree, Some(patch))
            .await
    }

    async fn append_mailbox_inner(
        &self,
        session: SessionId,
        target: ProcInstance,
        mut input: MailboxInput,
        worktree: Option<MailboxWorktreeMutation>,
        patch: Option<(SessionId, Bytes)>,
    ) -> Result<MailboxAppend> {
        let child = match &input.kind {
            EnvelopeKind::System { event } => event.child(),
            EnvelopeKind::Message => None,
        };
        let volume = Volume::Session(session.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let mut batch = self.volumes.orchestration_batch(session.0, &view)?;
        let mut writes = Vec::new();
        self.externalize_mailbox_body(&batch, target, &mut input, &mut writes)
            .await?;
        if let Some((child_session, patch)) = patch {
            let EnvelopeKind::System {
                event:
                    SystemEvent::ChildExited {
                        child,
                        delivery: Some(delivery),
                        ..
                    },
            } = &mut input.kind
            else {
                return Err(invalid_store(
                    "a mailbox patch requires a child worktree delivery",
                ));
            };
            if delivery.patch_artifact.is_some() {
                return Err(invalid_store("mailbox worktree patch is already attached"));
            }
            let owner = if child_session == session {
                exact_target(&view, session, *child).await?
            } else {
                if worktree.is_some() {
                    return Err(GateError::Unauthorized.into());
                }
                let source = self
                    .volumes
                    .open_view(Volume::Session(child_session.0))
                    .await?;
                let child = exact_target(&source, child_session, *child).await?;
                if child.spawned_by != Some(target.proc_id) || !child.state.is_terminal() {
                    return Err(GateError::Unauthorized.into());
                }
                exact_target(&view, session, target).await?
            };
            delivery.patch_artifact = Some(
                self.stage_mailbox_artifact(&view, &owner, &patch, "Worktree patch", &mut writes)
                    .await?,
            );
        }
        let result = stage_mailbox(&mut batch, target, input).await?;
        if !result.appended {
            self.volumes.lease_time(&lease).await?;
            return Ok(result);
        }
        if let Some(MailboxWorktreeMutation::Put { previous, next }) = worktree {
            check_child_worktree(child, &next)?;
            batch.put_worktree(previous.as_ref(), &next)?;
        }
        self.volumes
            .commit_orchestration(&lease, batch, writes)
            .await?;
        Ok(result)
    }

    pub(crate) async fn pending_mailbox(
        &self,
        session: SessionId,
        target: ProcInstance,
    ) -> Result<Vec<MailboxEnvelope>> {
        let volume = Volume::Session(session.0);
        let view = self.volumes.open_view(volume).await?;
        let generation = positive_generation(target)?;
        exact_target(&view, session, target).await?;
        let proc = target.proc_id.0;
        let key = StoreKey::MailboxHead(proc);
        let Some(wire) = view.get(&key.encode()).await? else {
            return Ok(Vec::new());
        };
        let MailboxRecord::<MailboxEnvelope>::Head {
            instance_gen,
            pending,
            ..
        } = MailboxRecord::decode_at(session.0, key, &wire)?
        else {
            return Err(invalid_store("mailbox head has the wrong kind"));
        };
        if instance_gen > generation {
            return Err(GateError::StaleInstance.into());
        }
        if instance_gen < generation {
            return Ok(Vec::new());
        }
        let mut envelopes = Vec::with_capacity(pending.len());
        for seq in pending {
            let key = StoreKey::Mailbox { proc, seq };
            let wire = view
                .get(&key.encode())
                .await?
                .ok_or_else(|| invalid_store("pending mailbox row is missing"))?;
            let MailboxRecord::<MailboxEnvelope>::Envelope {
                instance_gen,
                envelope,
                ..
            } = MailboxRecord::decode_at(session.0, key, &wire)?
            else {
                return Err(invalid_store("pending mailbox record is not an envelope"));
            };
            if instance_gen != generation
                || envelope.to != target.proc_id
                || envelope.seq != seq.get()
                || envelope.consumed_ms.is_some()
            {
                return Err(invalid_store(
                    "pending mailbox row does not match its index",
                ));
            }
            envelope.validate_for_session(session).map_err(host_error)?;
            envelopes.push(envelope);
        }
        Ok(envelopes)
    }

    pub(crate) async fn consume_mailbox(
        &self,
        session: SessionId,
        target: ProcInstance,
        envelopes: &[MailboxEnvelope],
        consumed_ms: u64,
    ) -> Result<()> {
        let volume = Volume::Session(session.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let mut batch = self.volumes.orchestration_batch(session.0, &view)?;
        stage_mailbox_consume(&mut batch, target, envelopes, consumed_ms).await?;
        self.volumes
            .commit_orchestration(&lease, batch, Vec::new())
            .await?;
        Ok(())
    }
}

fn check_child_worktree(child: Option<ProcInstance>, lease: &WorktreeLease) -> Result<()> {
    if child.is_none_or(|child| {
        child.proc_id.0 != lease.proc || child.instance_gen != lease.instance_gen.get()
    }) {
        return Err(invalid_store(
            "worktree mutation does not belong to the mailbox event child",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
