//! Octoii Ring 0 Microkernel state machine and `octoii/v1` RPC dispatcher.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use octoii_core::{
    ActorId, ArtifactBlob, ArtifactMeta, AskId, AskRecord, AskRequest, AskStatus, BlockedKind,
    Caps, DeliveryMode, EventSubId, ExitReason, GrantClaims, GrantId, GrepMatch, GrepQuery,
    KernelError, KernelEventKind, MAX_ARTIFACT_BYTES, MAX_QUEUE_TEXT_BYTES,
    MAX_SESSION_ARTIFACT_BYTES, MAX_SESSION_QUEUE_ITEMS, NodeId, ParentExitPolicy, PressureLevel,
    ProcActivity, ProcId, ProcInstance, ProcIo, ProcReadSnapshot, PtySize, QueueItem, QueueItemId,
    QueueItemStatus, Session, SessionId, SessionStatus, SignedGrant, SizeClaimMode,
    SizeOwnerSnapshot, StopSignal, TerminalAttachmentId, TerminalRole, format_attributed_text,
    format_pty_injection, sanitize_untrusted_text, validate_artifact_hash,
};
use octoii_layout::SessionLayout;
use octoii_osc::filter::StreamEvent;
use octoii_osc::open_osc::{Osc133Kind, Osc7501Kind, Osc7501Payload, Osc7501State};
use octoii_osc::osc7901::Osc7901Op;
use octoii_protocol::{
    EventSubscription, NodeInfo, NodeMetrics, OpenAskRequest, ProcStateView, ProcView, RpcCall,
    RpcReply, SendProcMessageRequest, SpawnProcRequest, TerminalAttached, TerminalStreamEvent,
};
use octoii_runtime::{Clock, LocalNode};
use octoii_stream::checkpoint::{HistoryPage, ViewportCheckpoint, VtModeBits};
use octoii_term::{
    AttachFrame, ControlPrincipal, EngineEvent, TermHandle, TermState,
    TerminalAttachment as PtyAttachment, ViewerId, ViewerRole,
};
use octoii_vault_proxy::policy::SecretBinding;
use tokio::sync::{Mutex as AsyncMutex, broadcast, watch};
use zeroize::Zeroizing;

use crate::fs_read::read_scoped_file_slice;
use crate::pipe::PipeHandle;
use crate::pty::{PtyManager, build_spawn_spec, to_term_key, to_term_size};
use crate::runtime::{
    KernelRuntime, PtyPipeline, SubscribedEventStream, pressure, process_control,
};
use crate::store::KernelPersistence;

const MAX_IDEMPOTENCY_ENTRIES: usize = 2048;
const MAX_READ_HISTORY_LINES: u16 = 2000;
const MAX_GREP_SCAN_LINES: usize = 20_000;
const GREP_PAGE_SIZE: usize = 256;

/// Authenticated caller identity, session scope, and delegated grant claims returned by `Microkernel::authorize`.
struct CallerIdentity {
    actor: ActorId,
    allowed_sessions: Option<BTreeSet<SessionId>>,
    grant_claims: Option<GrantClaims>,
}

/// Result of dispatching one `RpcCall`; streaming calls also attach a PTY or event stream.
pub struct DispatchOutcome {
    pub reply: RpcReply,
    pub stream: Option<AttachedStream>,
    pub events: Option<SubscribedEventStream>,
}

impl DispatchOutcome {
    fn ok(reply: RpcReply) -> Self {
        Self {
            reply,
            stream: None,
            events: None,
        }
    }
}

/// Live PTY attachment handed to the connection transport for streaming.
///
/// Consumes the already-filtered, batched, and deduplicated per-PTY broadcast stream
/// produced by the daemon's always-on headless PTY pump (single source of truth).
pub struct AttachedStream {
    pub target: ProcInstance,
    pub attachment_id: TerminalAttachmentId,
    pub handle: TermHandle,
    pub stream_rx: broadcast::Receiver<TerminalStreamEvent>,
    pub(crate) _pty_attachment: PtyAttachment,
}

#[derive(Clone)]
enum ProcBackend {
    Pty(TermHandle),
    Pipe(Arc<PipeHandle>),
}

struct LiveProc {
    view: ProcView,
    backend: ProcBackend,
    stream_tx: Option<broadcast::Sender<TerminalStreamEvent>>,
    stopping_by_caller: bool,
}

#[derive(Clone)]
struct AttachmentRecord {
    target: ProcInstance,
    role: TerminalRole,
    attachment_gen: u64,
    owner_epoch: Option<u64>,
}

struct KernelStore {
    sessions: BTreeMap<SessionId, Session>,
    procs: BTreeMap<ProcInstance, LiveProc>,
    attachments: BTreeMap<TerminalAttachmentId, AttachmentRecord>,
    asks: BTreeMap<AskId, AskRecord>,
    ask_open_idem: BTreeMap<String, AskId>,
    ask_reply_idem: BTreeMap<String, AskRecord>,
    artifacts: BTreeMap<(SessionId, String), ArtifactMeta>,
    artifact_put_idem: BTreeMap<String, ArtifactMeta>,
    queue: Vec<QueueItem>,
    send_idem: BTreeMap<String, QueueItem>,
    spawn_idem: BTreeMap<String, ProcView>,
    grant_spawn_counts: BTreeMap<GrantId, u32>,
    draining_procs: BTreeSet<ProcInstance>,
    event_subs: BTreeMap<EventSubId, watch::Sender<bool>>,
}

/// Shared microkernel instance.
#[derive(Clone)]
pub struct Microkernel {
    node: LocalNode,
    clock: Clock,
    started_ms: u64,
    vault_proxy_addr: Arc<StdMutex<Option<String>>>,
    runtime: KernelRuntime,
    persistence: KernelPersistence,
    pty: Arc<AsyncMutex<PtyManager>>,
    store: Arc<StdMutex<KernelStore>>,
    next_attachment_id: Arc<AtomicU64>,
    next_event_sub_id: Arc<AtomicU64>,
    proc_events: broadcast::Sender<ProcView>,
}

impl Microkernel {
    pub fn new(node: LocalNode, clock: Clock) -> std::io::Result<Self> {
        let pty = PtyManager::new(node.holder_dir(), node.credentials())?;
        Self::with_pty_manager(node, clock, pty)
    }

    pub fn with_holder_exe(
        node: LocalNode,
        clock: Clock,
        holder_exe: PathBuf,
    ) -> std::io::Result<Self> {
        let pty =
            PtyManager::new_with_holder_exe(node.holder_dir(), holder_exe, node.credentials())?;
        Self::with_pty_manager(node, clock, pty)
    }

    fn with_pty_manager(
        node: LocalNode,
        clock: Clock,
        pty: PtyManager,
    ) -> std::io::Result<Self> {
        let persistence = KernelPersistence::open(node.storage_dir())?;
        let sessions = persistence.load_sessions()?;
        let revocations = persistence.load_revocations()?;
        let asks = persistence.load_asks()?;
        let artifacts = persistence.load_artifacts()?;
        let queue = persistence.load_queue_items()?;
        let runtime = KernelRuntime::new();
        runtime.load_revocations(revocations);
        let started_ms = clock.now_ms();
        let (proc_events, _) = broadcast::channel(256);
        Ok(Self {
            node,
            clock,
            started_ms,
            vault_proxy_addr: Arc::new(StdMutex::new(None)),
            runtime,
            persistence,
            pty: Arc::new(AsyncMutex::new(pty)),
            store: Arc::new(StdMutex::new(KernelStore {
                sessions,
                procs: BTreeMap::new(),
                attachments: BTreeMap::new(),
                asks,
                ask_open_idem: BTreeMap::new(),
                ask_reply_idem: BTreeMap::new(),
                artifacts,
                artifact_put_idem: BTreeMap::new(),
                queue,
                send_idem: BTreeMap::new(),
                spawn_idem: BTreeMap::new(),
                grant_spawn_counts: BTreeMap::new(),
                draining_procs: BTreeSet::new(),
                event_subs: BTreeMap::new(),
            })),
            next_attachment_id: Arc::new(AtomicU64::new(1)),
            next_event_sub_id: Arc::new(AtomicU64::new(1)),
            proc_events,
        })
    }

    pub fn node(&self) -> &LocalNode {
        &self.node
    }

    pub fn node_id(&self) -> NodeId {
        self.node.node_id()
    }

    pub fn runtime(&self) -> &KernelRuntime {
        &self.runtime
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn set_vault_proxy_addr(&self, addr: Option<String>) {
        if let Ok(mut guard) = self.vault_proxy_addr.lock() {
            *guard = addr;
        }
    }

    pub fn vault_proxy_addr(&self) -> Option<String> {
        self.vault_proxy_addr.lock().ok().and_then(|g| g.clone())
    }

    /// Authorizes an incoming call. Local UDS root calls pass `is_local_root = true` and empty
    /// `grant_chain`; remote/delegated calls MUST present a valid Ed25519 `SignedGrant` chain.
    fn authorize(
        &self,
        is_local_root: bool,
        grant_chain: &[SignedGrant],
        required_caps: Caps,
        session: Option<SessionId>,
    ) -> Result<CallerIdentity, KernelError> {
        if is_local_root && grant_chain.is_empty() {
            return Ok(CallerIdentity {
                actor: self.node.root_actor(),
                allowed_sessions: None,
                grant_claims: None,
            });
        }
        let claims = self.runtime.verify_grant(
            self.node.root_actor(),
            grant_chain,
            self.clock.now_ms(),
            required_caps,
            session,
            Some(self.node.node_id()),
        )?;
        Ok(CallerIdentity {
            actor: claims.subject,
            allowed_sessions: claims.scope.sessions.clone(),
            grant_claims: Some(claims),
        })
    }

    pub fn unwatch_events(&self, sub_id: EventSubId) {
        if let Ok(mut guard) = self.store.lock()
            && let Some(cancel_tx) = guard.event_subs.remove(&sub_id)
        {
            let _ = cancel_tx.send(true);
        }
    }

    /// Dispatches a single `octoii/v1` RPC call.
    pub async fn dispatch(
        &self,
        is_local_root: bool,
        grant_chain: &[SignedGrant],
        call: RpcCall,
    ) -> Result<DispatchOutcome, KernelError> {
        match call {
            RpcCall::NodeInfo => {
                self.authorize(is_local_root, grant_chain, Caps::READ, None)?;
                Ok(DispatchOutcome {
                    reply: RpcReply::NodeInfo(NodeInfo {
                        node_id: self.node.node_id(),
                        name: self.node.name().to_string(),
                        os: std::env::consts::OS.to_string(),
                        arch: std::env::consts::ARCH.to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        vault_proxy_addr: self.vault_proxy_addr(),
                    }),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::NodeMetrics => {
                self.authorize(is_local_root, grant_chain, Caps::READ, None)?;
                let active_local_procs = {
                    let guard = self
                        .store
                        .lock()
                        .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                    guard
                        .procs
                        .values()
                        .filter(|p| !p.view.state.is_terminal())
                        .count() as u32
                };
                let disk_available_percent = pressure::disk_available_percent(self.node.root());
                let disk_pressure = disk_available_percent
                    .map(pressure::classify_disk_available_percent)
                    .unwrap_or(PressureLevel::Normal);
                let (memory_pressure, cpu_io_pressure) = sample_compute_pressure();
                Ok(DispatchOutcome {
                    reply: RpcReply::NodeMetrics(NodeMetrics {
                        uptime_ms: self.clock.now_ms().saturating_sub(self.started_ms),
                        active_local_procs,
                        disk_available_percent,
                        disk_pressure,
                        memory_pressure,
                        cpu_io_pressure,
                    }),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::SessionCreate {
                title,
                fs_scope,
                tags,
            } => {
                let caller = self.authorize(is_local_root, grant_chain, Caps::SPAWN, None)?;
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
                    caller.actor,
                    Some(session.id),
                    KernelEventKind::SessionUpdated {
                        session_id: session.id,
                        rev: session.rev,
                        status: session.status,
                    },
                );
                Ok(DispatchOutcome::ok(RpcReply::Session(session)))
            }
            RpcCall::SessionList => {
                let caller = self.authorize(is_local_root, grant_chain, Caps::READ, None)?;
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let sessions = guard
                    .sessions
                    .values()
                    .filter(|s| {
                        caller
                            .allowed_sessions
                            .as_ref()
                            .is_none_or(|allowed| allowed.contains(&s.id))
                    })
                    .cloned()
                    .collect();
                Ok(DispatchOutcome::ok(RpcReply::Sessions(sessions)))
            }
            RpcCall::SessionGet { session_id } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let session = guard
                    .sessions
                    .get(&session_id)
                    .cloned()
                    .ok_or_else(|| KernelError::enoent(format!("session {session_id} not found")))?;
                Ok(DispatchOutcome {
                    reply: RpcReply::Session(session),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::SessionUpdateState {
                session_id,
                expected_rev,
                status,
            } => {
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::ADMIN, Some(session_id))?;
                let now = self.clock.now_ms();
                let (updated, procs_to_stop, artifact_gc) = {
                    let mut guard = self
                        .store
                        .lock()
                        .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                    let session = guard.sessions.get_mut(&session_id).ok_or_else(|| {
                        KernelError::enoent(format!("session {session_id} not found"))
                    })?;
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
                    let procs_to_stop: Vec<ProcInstance> = if matches!(
                        status,
                        SessionStatus::Archived | SessionStatus::Deleted
                    ) {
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
                            if entry.session_id == session_id
                                && entry.status == QueueItemStatus::Queued
                            {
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
                        .map_err(|e| {
                            KernelError::einternal(format!("gc session artifacts failed: {e}"))
                        })?;
                }
                for inst in procs_to_stop {
                    let _ = self.stop_proc(inst, StopSignal::Terminate, true).await;
                }
                self.runtime.events().publish(
                    now,
                    caller.actor,
                    Some(updated.id),
                    KernelEventKind::SessionUpdated {
                        session_id: updated.id,
                        rev: updated.rev,
                        status: updated.status,
                    },
                );
                Ok(DispatchOutcome::ok(RpcReply::Session(updated)))
            }
            RpcCall::SessionUpdateLayout {
                session_id,
                expected_rev,
                layout,
            } => {
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                if layout.session_id != session_id {
                    return Err(KernelError::eperm("layout session_id mismatch"));
                }
                let encoded = layout
                    .to_metadata_bytes()
                    .map_err(|e| KernelError::einternal(e.to_string()))?;
                let now = self.clock.now_ms();
                let mut guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let session = guard
                    .sessions
                    .get_mut(&session_id)
                    .ok_or_else(|| KernelError::enoent(format!("session {session_id} not found")))?;
                session.update_metadata(expected_rev, encoded, now)?;
                let updated = session.clone();
                drop(guard);
                self.persistence
                    .save_session(&updated)
                    .map_err(|e| KernelError::einternal(format!("persist session failed: {e}")))?;
                self.runtime.events().publish(
                    now,
                    caller.actor,
                    Some(updated.id),
                    KernelEventKind::SessionUpdated {
                        session_id: updated.id,
                        rev: updated.rev,
                        status: updated.status,
                    },
                );
                Ok(DispatchOutcome::ok(RpcReply::Session(updated)))
            }
            RpcCall::SessionFsRead {
                session_id,
                path,
                start_line,
                max_lines,
            } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let fs_scope = {
                    let guard = self
                        .store
                        .lock()
                        .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                    let session = guard.sessions.get(&session_id).ok_or_else(|| {
                        KernelError::enoent(format!("session {session_id} not found"))
                    })?;
                    session.fs_scope.clone()
                };
                let slice = tokio::task::spawn_blocking(move || {
                    read_scoped_file_slice(&fs_scope, &path, start_line, max_lines)
                })
                .await
                .map_err(|e| KernelError::einternal(e.to_string()))??;
                Ok(DispatchOutcome {
                    reply: RpcReply::FileSlice(slice),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::ProcSpawn(req) => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    Caps::SPAWN,
                    Some(req.session_id),
                )?;
                let view = self.spawn_proc(req, caller).await?;
                Ok(DispatchOutcome::ok(RpcReply::Proc(view)))
            }
            RpcCall::ProcList { session_id } => {
                let caller = self.authorize(is_local_root, grant_chain, Caps::READ, session_id)?;
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let procs = guard
                    .procs
                    .values()
                    .filter(|p| {
                        session_id.is_none_or(|sid| p.view.session_id == sid)
                            && caller
                                .allowed_sessions
                                .as_ref()
                                .is_none_or(|allowed| allowed.contains(&p.view.session_id))
                    })
                    .map(|p| p.view.clone())
                    .collect();
                Ok(DispatchOutcome::ok(RpcReply::Procs(procs)))
            }
            RpcCall::ProcGet { target } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let view = guard
                    .procs
                    .get(&target)
                    .map(|p| p.view.clone())
                    .ok_or_else(|| KernelError::enoent(format!("proc {} not found", target.proc_id)))?;
                Ok(DispatchOutcome {
                    reply: RpcReply::Proc(view),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::ProcStop {
                target,
                signal,
                cascade,
            } => {
                let session_id = self.proc_session(target)?;
                let required_caps = match signal {
                    StopSignal::Interrupt => Caps::SEND,
                    StopSignal::Terminate | StopSignal::Kill => Caps::ADMIN,
                };
                self.authorize(is_local_root, grant_chain, required_caps, Some(session_id))?;
                let stopped = self.stop_proc(target, signal, cascade).await?;
                Ok(DispatchOutcome::ok(RpcReply::Stopped(stopped)))
            }
            RpcCall::ProcRead {
                target,
                history_lines,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let snapshot = self.read_proc(target, history_lines).await?;
                Ok(DispatchOutcome::ok(RpcReply::ProcSnapshot(snapshot)))
            }
            RpcCall::ProcGrep { target, query } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let matches = self.grep_proc(target, query).await?;
                Ok(DispatchOutcome::ok(RpcReply::GrepMatches(matches)))
            }
            RpcCall::ProcPause { target } => {
                let session_id = self.proc_session(target)?;
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                self.pause_or_resume_proc(target, true, caller.actor)?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::ProcResume { target } => {
                let session_id = self.proc_session(target)?;
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                self.pause_or_resume_proc(target, false, caller.actor)?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::ProcWait {
                waiter,
                targets,
                timeout_ms,
            } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, None)?;
                let view = self.wait_procs(waiter, targets, timeout_ms).await?;
                Ok(DispatchOutcome {
                    reply: RpcReply::Proc(view),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::ProcPipeWrite {
                target,
                bytes,
                close_stdin,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                let (handle, is_terminal) = self.proc_pipe_handle(target)?;
                if is_terminal {
                    return Err(KernelError::ebusy("cannot write to exited proc"));
                }
                handle.write_stdin(&bytes, close_stdin).await?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::ProcPipeRead {
                target,
                max_bytes,
                timeout_ms,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let (handle, _) = self.proc_pipe_handle(target)?;
                let chunk = handle
                    .read_chunk(usize::try_from(max_bytes).unwrap_or(usize::MAX), timeout_ms)
                    .await;
                Ok(DispatchOutcome::ok(RpcReply::PipeChunk(chunk)))
            }
            RpcCall::TerminalAttach {
                target,
                role,
                initial_size,
            } => {
                let session_id = self.proc_session(target)?;
                let caps = match role {
                    TerminalRole::Observer => Caps::READ,
                    TerminalRole::Controller => Caps::SEND,
                };
                self.authorize(is_local_root, grant_chain, caps, Some(session_id))?;
                self.attach_terminal(target, role, initial_size).await
            }
            RpcCall::TerminalDetach {
                target,
                attachment_id,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                self.detach_terminal(target, attachment_id).await?;
                Ok(DispatchOutcome {
                    reply: RpcReply::Ack,
                    stream: None,
                    events: None,
                })
            }
            RpcCall::TerminalInput {
                target,
                attachment_id,
                keys,
                expected_prompt_id,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                let (handle, rec) = self.require_attachment(target, attachment_id)?;
                if rec.role != TerminalRole::Controller {
                    return Err(KernelError::eperm("observer attachment cannot write input"));
                }
                if let Some(prompt_id) = expected_prompt_id {
                    let valid = self
                        .runtime
                        .pty_pipeline(target.proc_id)
                        .and_then(|pipe| pipe.lock().ok().map(|mut g| g.validate_prompt_click(&prompt_id)))
                        .unwrap_or(false);
                    if !valid {
                        return Err(KernelError::erev_conflict(format!(
                            "stale or mismatched expected_prompt_id '{prompt_id}'"
                        )));
                    }
                } else if let Some(pipe) = self.runtime.pty_pipeline(target.proc_id)
                    && let Ok(mut guard) = pipe.lock()
                {
                    guard.clear_active_prompt();
                }
                let viewer = ViewerId(attachment_id.0);
                let owner_epoch = match rec.owner_epoch {
                    Some(epoch) => epoch,
                    None => {
                        let epoch = handle
                            .set_owner(viewer, rec.attachment_gen)
                            .await
                            .map_err(|e| KernelError::einternal(e.to_string()))?;
                        if let Ok(mut guard) = self.store.lock()
                            && let Some(entry) = guard.attachments.get_mut(&attachment_id)
                        {
                            entry.owner_epoch = Some(epoch);
                        }
                        epoch
                    }
                };
                let term_keys: Vec<_> = keys.into_iter().map(to_term_key).collect();
                handle
                    .send_keys(viewer, rec.attachment_gen, owner_epoch, &term_keys)
                    .await
                    .map_err(|e| KernelError::einternal(e.to_string()))?;
                Ok(DispatchOutcome {
                    reply: RpcReply::Ack,
                    stream: None,
                    events: None,
                })
            }
            RpcCall::TerminalClaimSize {
                target,
                attachment_id,
                mode,
                size,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let (handle, rec) = self.require_attachment(target, attachment_id)?;
                let writable = rec.role == TerminalRole::Controller;
                let (snapshot, resized) =
                    self.runtime
                        .claim_size(target.proc_id, attachment_id, writable, mode, size)?;
                if resized && let Some(owner) = snapshot.owner {
                    self.apply_pty_size(owner, snapshot.size, &handle).await?;
                }
                Ok(DispatchOutcome {
                    reply: RpcReply::SizeOwner(snapshot),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::TerminalReleaseSize {
                target,
                attachment_id,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let (handle, _) = self.require_attachment(target, attachment_id)?;
                let snapshot = match self.runtime.release_size(target.proc_id, attachment_id) {
                    Some((snap, resized)) => {
                        if resized && let Some(next_owner) = snap.owner {
                            self.apply_pty_size(next_owner, snap.size, &handle).await?;
                        }
                        snap
                    }
                    None => SizeOwnerSnapshot {
                        owner: None,
                        size_epoch: 0,
                        size: PtySize::default(),
                    },
                };
                Ok(DispatchOutcome {
                    reply: RpcReply::SizeOwner(snapshot),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::TerminalHistory {
                target,
                before_line,
                max_lines,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let handle = self.proc_pty_handle(target)?;
                let limit = usize::from(max_lines.clamp(1, 2000));
                let page = handle.fetch_scrollback(before_line, limit);
                let start_line = page.lines.first().map(|l| l.line).unwrap_or(0);
                let end_line = page.lines.last().map(|l| l.line).unwrap_or(0);
                let mut raw = Vec::new();
                for line in &page.lines {
                    raw.extend_from_slice(line.ansi.as_bytes());
                    raw.push(b'\n');
                }
                let history = HistoryPage::build(start_line, end_line, &raw, page.next_before.is_some());
                Ok(DispatchOutcome {
                    reply: RpcReply::History(history),
                    stream: None,
                    events: None,
                })
            }
            RpcCall::GrantRevoke { grant_id } => {
                self.authorize(is_local_root, grant_chain, Caps::ADMIN, None)?;
                self.runtime.revoke_grant(grant_id);
                let (grants, actors) = self.runtime.snapshot_revocations();
                self.persistence
                    .save_revocations(&grants, &actors)
                    .map_err(|e| KernelError::einternal(format!("persist revocations failed: {e}")))?;
                Ok(DispatchOutcome {
                    reply: RpcReply::Ack,
                    stream: None,
                    events: None,
                })
            }
            RpcCall::ActorRevoke { actor } => {
                self.authorize(is_local_root, grant_chain, Caps::ADMIN, None)?;
                self.runtime.revoke_actor(actor);
                let (grants, actors) = self.runtime.snapshot_revocations();
                self.persistence
                    .save_revocations(&grants, &actors)
                    .map_err(|e| KernelError::einternal(format!("persist revocations failed: {e}")))?;
                Ok(DispatchOutcome {
                    reply: RpcReply::Ack,
                    stream: None,
                    events: None,
                })
            }
            RpcCall::VaultBindSecret {
                caller_token,
                secret_ref,
                allowed_hosts,
                header_name,
                header_prefix,
                secret_value,
            } => {
                self.authorize(is_local_root, grant_chain, Caps::ADMIN, None)?;
                let binding = SecretBinding {
                    secret_ref,
                    allowed_hosts,
                    header_name,
                    value_prefix: header_prefix,
                    allow_private: false,
                };
                self.runtime.secret_vault().insert(
                    caller_token,
                    binding,
                    Zeroizing::new(secret_value),
                );
                Ok(DispatchOutcome {
                    reply: RpcReply::Ack,
                    stream: None,
                    events: None,
                })
            }
            RpcCall::VaultRevokeCaller { caller_token } => {
                self.authorize(is_local_root, grant_chain, Caps::ADMIN, None)?;
                self.runtime.secret_vault().revoke_caller(&caller_token);
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::EventsWatch {
                after_seq,
                session_id,
            } => {
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::READ, session_id)?;
                let sub_id =
                    EventSubId(self.next_event_sub_id.fetch_add(1, Ordering::Relaxed));
                let (latest_seq, stream, cancel_tx) = self.runtime.events().subscribe(
                    sub_id,
                    after_seq,
                    session_id,
                    caller.allowed_sessions,
                );
                {
                    let mut guard = self
                        .store
                        .lock()
                        .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                    guard.event_subs.insert(sub_id, cancel_tx);
                }
                Ok(DispatchOutcome {
                    reply: RpcReply::EventSubscribed(EventSubscription { sub_id, latest_seq }),
                    stream: None,
                    events: Some(stream),
                })
            }
            RpcCall::EventsUnwatch { sub_id } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, None)?;
                self.unwatch_events(sub_id);
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::AskRequest(req) => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    Caps::SEND,
                    Some(req.session_id),
                )?;
                let record = self.open_ask(req, caller.actor)?;
                Ok(DispatchOutcome::ok(RpcReply::Ask(record)))
            }
            RpcCall::AskReply {
                id,
                digest,
                answer,
                idempotency_key,
            } => {
                let session_id = {
                    let guard = self
                        .store
                        .lock()
                        .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                    guard
                        .asks
                        .get(&id)
                        .map(|a| a.request.session_id)
                        .ok_or_else(|| KernelError::enoent(format!("ask {id} not found")))?
                };
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::APPROVE, Some(session_id))?;
                let record = self.reply_ask(id, caller.actor, digest, answer, idempotency_key)?;
                Ok(DispatchOutcome::ok(RpcReply::Ask(record)))
            }
            RpcCall::AskList {
                session_id,
                pending_only,
            } => {
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::READ, session_id)?;
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let asks = guard
                    .asks
                    .values()
                    .filter(|a| {
                        session_id.is_none_or(|sid| a.request.session_id == sid)
                            && caller
                                .allowed_sessions
                                .as_ref()
                                .is_none_or(|allowed| allowed.contains(&a.request.session_id))
                            && (!pending_only || a.status == AskStatus::Pending)
                    })
                    .cloned()
                    .collect();
                Ok(DispatchOutcome::ok(RpcReply::Asks(asks)))
            }
            RpcCall::ArtifactPut {
                session_id,
                mime,
                name,
                bytes,
                idempotency_key,
            } => {
                let caller =
                    self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                let meta =
                    self.put_artifact(session_id, caller.actor, mime, name, bytes, idempotency_key)?;
                Ok(DispatchOutcome::ok(RpcReply::ArtifactMeta(meta)))
            }
            RpcCall::ArtifactGet {
                session_id,
                hash_hex,
            } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let blob = self.get_artifact(session_id, &hash_hex).await?;
                Ok(DispatchOutcome::ok(RpcReply::ArtifactBlob(blob)))
            }
            RpcCall::ArtifactStat {
                session_id,
                hash_hex,
            } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                validate_artifact_hash(&hash_hex)?;
                let meta = {
                    let guard = self
                        .store
                        .lock()
                        .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                    guard
                        .artifacts
                        .get(&(session_id, hash_hex.clone()))
                        .cloned()
                        .ok_or_else(|| {
                            KernelError::enoent(format!("artifact {hash_hex} not found"))
                        })?
                };
                Ok(DispatchOutcome::ok(RpcReply::ArtifactMeta(meta)))
            }
            RpcCall::ArtifactList { session_id } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let artifacts = guard
                    .artifacts
                    .range((session_id, String::new())..)
                    .take_while(|((sid, _), _)| *sid == session_id)
                    .map(|(_, meta)| meta.clone())
                    .collect();
                Ok(DispatchOutcome::ok(RpcReply::Artifacts(artifacts)))
            }
            RpcCall::ProcSend(req) => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    Caps::SEND,
                    Some(req.session_id),
                )?;
                let item = self.send_proc_message(req, caller.actor).await?;
                Ok(DispatchOutcome::ok(RpcReply::QueueItem(item)))
            }
            RpcCall::QueueList {
                session_id,
                target,
                pending_only,
            } => {
                self.authorize(is_local_root, grant_chain, Caps::READ, Some(session_id))?;
                let guard = self
                    .store
                    .lock()
                    .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                let items = guard
                    .queue
                    .iter()
                    .filter(|item| {
                        item.session_id == session_id
                            && target.is_none_or(|t| item.target == Some(t))
                            && (!pending_only || item.status == QueueItemStatus::Queued)
                    })
                    .cloned()
                    .collect();
                Ok(DispatchOutcome::ok(RpcReply::QueueItems(items)))
            }
            RpcCall::QueueCancel {
                session_id,
                item_id,
            } => {
                self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                let item = self.cancel_queue_item(session_id, item_id)?;
                Ok(DispatchOutcome::ok(RpcReply::QueueItem(item)))
            }
            RpcCall::QueueClear { session_id, target } => {
                self.authorize(is_local_root, grant_chain, Caps::SEND, Some(session_id))?;
                let cleared = self.clear_queue(session_id, target)?;
                Ok(DispatchOutcome::ok(RpcReply::ClearedCount(cleared)))
            }
        }
    }

    /// Returns `(allowed, bracketed_paste)` for immediate PTY delivery on `proc_id`.
    ///
    /// Delivery is paused whenever the PTY is inside Alt-Screen (`?1049h`) without having
    /// explicitly declared `OSC 7501 state=idle`.
    pub fn can_deliver_to_pty(&self, proc_id: ProcId) -> (bool, bool) {
        let Some(pipeline) = self.runtime.pty_pipeline(proc_id) else {
            return (true, false);
        };
        let Ok(guard) = pipeline.lock() else {
            return (false, false);
        };
        let allowed = !(guard.in_alt_screen() && !guard.is_explicitly_idle());
        (allowed, guard.bracketed_paste())
    }

    async fn send_proc_message(
        &self,
        req: SendProcMessageRequest,
        actor: ActorId,
    ) -> Result<QueueItem, KernelError> {
        let now = self.clock.now_ms();
        let idem_key = req
            .idempotency_key
            .as_ref()
            .map(|key| format!("{}:{key}", req.session_id));

        let (item, live_target) = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            if let Some(key) = idem_key.as_deref()
                && let Some(cached) = guard.send_idem.get(key)
            {
                return Ok(cached.clone());
            }
            let session = guard.sessions.get(&req.session_id).ok_or_else(|| {
                KernelError::enoent(format!("session {} not found", req.session_id))
            })?;
            if session.status == SessionStatus::Deleted {
                return Err(KernelError::eperm(
                    "cannot send message inside deleted session",
                ));
            }
            if req.text.len() > MAX_QUEUE_TEXT_BYTES {
                return Err(KernelError::enospc(format!(
                    "message text length {} exceeds MAX_QUEUE_TEXT_BYTES ({MAX_QUEUE_TEXT_BYTES})",
                    req.text.len()
                )));
            }
            if let Some(inst) = req.target
                && let Some(live) = guard.procs.get(&inst)
                && live.view.session_id != req.session_id
            {
                return Err(KernelError::eperm(
                    "target proc belongs to a different session",
                ));
            }

            let sanitized = sanitize_untrusted_text(&req.text);
            if sanitized.is_empty() {
                return Err(KernelError::eperm("message text is empty after sanitization"));
            }

            if req.mode == DeliveryMode::Coalesce {
                let updated_opt = if let Some(existing) = guard.queue.iter_mut().rfind(|item| {
                    item.session_id == req.session_id
                        && item.target == req.target
                        && item.sender == actor
                        && item.status == QueueItemStatus::Queued
                }) {
                    let combined_len = existing.text.len() + 1 + sanitized.len();
                    if combined_len > MAX_QUEUE_TEXT_BYTES {
                        return Err(KernelError::enospc(format!(
                            "coalesced message text length {combined_len} exceeds MAX_QUEUE_TEXT_BYTES ({MAX_QUEUE_TEXT_BYTES})"
                        )));
                    }
                    let mut updated = existing.clone();
                    updated.text.push('\n');
                    updated.text.push_str(&sanitized);
                    self.persistence.save_queue_item(&updated).map_err(|e| {
                        KernelError::einternal(format!("persist queue item failed: {e}"))
                    })?;
                    *existing = updated.clone();
                    Some(updated)
                } else {
                    None
                };
                if let Some(updated) = updated_opt {
                    if let Some(key) = idem_key {
                        record_idem(&mut guard.send_idem, key, updated.clone());
                    }
                    return Ok(updated);
                }
            }

            let queued_count = guard
                .queue
                .iter()
                .filter(|item| {
                    item.session_id == req.session_id && item.status == QueueItemStatus::Queued
                })
                .count();
            if queued_count >= MAX_SESSION_QUEUE_ITEMS {
                return Err(KernelError::enospc(format!(
                    "session {} pending queue limit ({MAX_SESSION_QUEUE_ITEMS}) exceeded",
                    req.session_id
                )));
            }

            let force_attribute = req.attribute_sender || actor != self.node.root_actor();
            let item = QueueItem {
                id: QueueItemId(rand::random()),
                session_id: req.session_id,
                target: req.target,
                sender: actor,
                text: sanitized,
                mode: req.mode,
                status: QueueItemStatus::Queued,
                created_ms: now,
                delivered_ms: None,
                attribute_sender: force_attribute,
            };
            self.persistence
                .save_queue_item(&item)
                .map_err(|e| KernelError::einternal(format!("persist queue item failed: {e}")))?;

            match req.mode {
                DeliveryMode::Steer => {
                    if let Some(pos) = guard.queue.iter().position(|q| {
                        q.session_id == req.session_id && q.status == QueueItemStatus::Queued
                    }) {
                        guard.queue.insert(pos, item.clone());
                    } else {
                        guard.queue.push(item.clone());
                    }
                }
                DeliveryMode::Enqueue | DeliveryMode::Coalesce => {
                    guard.queue.push(item.clone());
                }
            }
            if let Some(key) = idem_key.as_ref() {
                record_idem(&mut guard.send_idem, key.clone(), item.clone());
            }

            let live_target = req.target.and_then(|inst| {
                guard
                    .procs
                    .get(&inst)
                    .filter(|live| matches!(live.view.state, ProcStateView::Running))
                    .and_then(|live| match &live.backend {
                        ProcBackend::Pty(_) => Some(inst),
                        ProcBackend::Pipe(_) => None,
                    })
            });
            (item, live_target)
        };

        self.runtime.events().publish(
            now,
            actor,
            Some(item.session_id),
            KernelEventKind::QueueEnqueued {
                session_id: item.session_id,
                target: item.target,
                item_id: item.id.0,
            },
        );

        if let Some(inst) = live_target {
            self.drain_queue_for_proc(item.session_id, inst).await;
            if let Ok(mut guard) = self.store.lock()
                && let Some(current) = guard.queue.iter().find(|q| q.id == item.id).cloned()
            {
                if let Some(key) = idem_key {
                    record_idem(&mut guard.send_idem, key, current.clone());
                }
                return Ok(current);
            }
        }

        Ok(item)
    }

    /// Drains all pending (`Queued`) messages targeted at `inst` (or session-wide `None`)
    /// whenever `inst` is a live PTY permitted to receive input (not in un-idled Alt-Screen).
    async fn drain_queue_for_proc(&self, session_id: SessionId, inst: ProcInstance) {
        let handle = {
            let Ok(mut guard) = self.store.lock() else {
                return;
            };
            if !guard.draining_procs.insert(inst) {
                return;
            }
            let handle = guard
                .procs
                .get(&inst)
                .filter(|live| {
                    live.view.session_id == session_id
                        && matches!(live.view.state, ProcStateView::Running)
                })
                .and_then(|live| match &live.backend {
                    ProcBackend::Pty(h) => Some(h.clone()),
                    ProcBackend::Pipe(_) => None,
                });
            match handle {
                Some(h) => h,
                None => {
                    guard.draining_procs.remove(&inst);
                    return;
                }
            }
        };

        loop {
            let (allowed, bracketed_paste) = self.can_deliver_to_pty(inst.proc_id);
            if !allowed {
                break;
            }
            let next_item = {
                let Ok(guard) = self.store.lock() else {
                    break;
                };
                guard
                    .queue
                    .iter()
                    .find(|q| {
                        q.session_id == session_id
                            && q.status == QueueItemStatus::Queued
                            && (q.target == Some(inst) || q.target.is_none())
                    })
                    .cloned()
            };
            let Some(item) = next_item else {
                break;
            };

            let payload_text = if item.attribute_sender {
                format_attributed_text(item.sender, &item.text)
            } else {
                item.text.clone()
            };
            let bytes = format_pty_injection(&payload_text, bracketed_paste);
            if handle.write_query_response(bytes).await.is_err() {
                break;
            }

            let delivered_now = self.clock.now_ms();
            let newly_delivered = {
                let Ok(mut guard) = self.store.lock() else {
                    break;
                };
                let mut changed = None;
                if let Some(entry) = guard.queue.iter_mut().find(|q| q.id == item.id)
                    && entry.status == QueueItemStatus::Queued
                {
                    let mut delivered = entry.clone();
                    delivered.status = QueueItemStatus::Delivered;
                    delivered.delivered_ms = Some(delivered_now);
                    if self.persistence.save_queue_item(&delivered).is_ok() {
                        *entry = delivered.clone();
                        changed = Some(delivered);
                    }
                }
                changed
            };
            if let Some(delivered) = newly_delivered {
                self.runtime.events().publish(
                    delivered_now,
                    delivered.sender,
                    Some(delivered.session_id),
                    KernelEventKind::QueueDelivered {
                        session_id: delivered.session_id,
                        target: inst,
                        item_id: delivered.id.0,
                    },
                );
            } else {
                break;
            }
        }

        if let Ok(mut guard) = self.store.lock() {
            guard.draining_procs.remove(&inst);
        }
    }

    fn cancel_queue_item(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<QueueItem, KernelError> {
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let entry = guard
            .queue
            .iter_mut()
            .find(|item| item.session_id == session_id && item.id == item_id)
            .ok_or_else(|| KernelError::enoent(format!("queue item {item_id} not found")))?;
        if entry.status != QueueItemStatus::Queued {
            return Err(KernelError::ebusy("queue item is not pending"));
        }
        let mut updated = entry.clone();
        updated.status = QueueItemStatus::Cancelled;
        self.persistence
            .save_queue_item(&updated)
            .map_err(|e| KernelError::einternal(format!("persist cancelled queue item failed: {e}")))?;
        *entry = updated.clone();
        Ok(updated)
    }

    fn clear_queue(
        &self,
        session_id: SessionId,
        target: Option<ProcInstance>,
    ) -> Result<u32, KernelError> {
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let mut cleared: u32 = 0;
        for entry in &mut guard.queue {
            if entry.session_id == session_id
                && entry.status == QueueItemStatus::Queued
                && target.is_none_or(|t| entry.target == Some(t))
            {
                let mut updated = entry.clone();
                updated.status = QueueItemStatus::Cancelled;
                self.persistence.save_queue_item(&updated).map_err(|e| {
                    KernelError::einternal(format!("persist cleared queue item failed: {e}"))
                })?;
                *entry = updated;
                cleared = cleared.saturating_add(1);
            }
        }
        Ok(cleared)
    }

    fn put_artifact(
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
        if let Some(existing) = guard.artifacts.get(&(session_id, hash_hex.clone())).cloned() {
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

    async fn get_artifact(
        &self,
        session_id: SessionId,
        hash_hex: &str,
    ) -> Result<ArtifactBlob, KernelError> {
        validate_artifact_hash(hash_hex)?;
        let meta = {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            guard
                .artifacts
                .get(&(session_id, hash_hex.to_string()))
                .cloned()
                .ok_or_else(|| KernelError::enoent(format!("artifact {hash_hex} not found")))?
        };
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

    fn open_ask(
        &self,
        req: OpenAskRequest,
        actor: ActorId,
    ) -> Result<AskRecord, KernelError> {
        let now = self.clock.now_ms();
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        if let Some(key) = req.idempotency_key.as_deref()
            && let Some(existing_id) = guard.ask_open_idem.get(key)
            && let Some(existing) = guard.asks.get(existing_id)
        {
            return Ok(existing.clone());
        }
        let session = guard.sessions.get(&req.session_id).ok_or_else(|| {
            KernelError::enoent(format!("session {} not found", req.session_id))
        })?;
        if session.status == SessionStatus::Deleted {
            return Err(KernelError::eperm("cannot open ask inside deleted session"));
        }
        let id = AskId(rand::random());
        let record = AskRecord::open(AskRequest {
            id,
            session_id: req.session_id,
            proc: req.proc,
            kind: req.kind,
            summary: req.summary,
            choices: req.choices,
            digest: req.digest,
            allowed_approvers: req.allowed_approvers,
            created_ms: now,
        })?;
        self.persistence
            .save_ask(&record)
            .map_err(|e| KernelError::einternal(format!("persist ask failed: {e}")))?;
        if let Some(key) = req.idempotency_key {
            if guard.ask_open_idem.len() >= MAX_IDEMPOTENCY_ENTRIES {
                guard.ask_open_idem.clear();
            }
            guard.ask_open_idem.insert(key, id);
        }
        guard.asks.insert(id, record.clone());
        drop(guard);

        self.runtime.events().publish(
            now,
            actor,
            Some(record.request.session_id),
            KernelEventKind::AskOpened {
                ask: record.request.clone(),
            },
        );
        Ok(record)
    }

    fn reply_ask(
        &self,
        id: AskId,
        approver: ActorId,
        digest: [u8; 32],
        answer: String,
        idempotency_key: Option<String>,
    ) -> Result<AskRecord, KernelError> {
        let now = self.clock.now_ms();
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        if let Some(key) = idempotency_key.as_deref()
            && let Some(cached) = guard.ask_reply_idem.get(key)
        {
            return Ok(cached.clone());
        }
        let record = guard
            .asks
            .get_mut(&id)
            .ok_or_else(|| KernelError::enoent(format!("ask {id} not found")))?;
        record.apply_reply(approver, digest, answer, now)?;
        let updated = record.clone();
        self.persistence
            .save_ask(&updated)
            .map_err(|e| KernelError::einternal(format!("persist ask reply failed: {e}")))?;
        if let Some(key) = idempotency_key {
            if guard.ask_reply_idem.len() >= MAX_IDEMPOTENCY_ENTRIES {
                guard.ask_reply_idem.clear();
            }
            guard.ask_reply_idem.insert(key, updated.clone());
        }
        drop(guard);

        self.runtime.events().publish(
            now,
            approver,
            Some(updated.request.session_id),
            KernelEventKind::AskReplied {
                id,
                session_id: updated.request.session_id,
                status: updated.status,
                approver,
            },
        );
        Ok(updated)
    }

    async fn spawn_proc(
        &self,
        req: SpawnProcRequest,
        caller: CallerIdentity,
    ) -> Result<ProcView, KernelError> {
        let actor = caller.actor;
        let idem_key = req
            .idempotency_key
            .as_ref()
            .map(|key| format!("{}:{key}", req.session_id));

        if req.io == ProcIo::Pty && !req.size.is_valid() {
            return Err(KernelError::einternal("invalid PTY dimensions"));
        }

        let session = {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            if let Some(key) = idem_key.as_deref()
                && let Some(cached) = guard.spawn_idem.get(key)
            {
                return Ok(cached.clone());
            }
            let session = guard
                .sessions
                .get(&req.session_id)
                .cloned()
                .ok_or_else(|| {
                    KernelError::enoent(format!("session {} not found", req.session_id))
                })?;

            // Enforce GrantScope & GrantBudget ceilings for delegated callers (RFC-0002 §2.1).
            if let Some(claims) = &caller.grant_claims {
                if req.access_mode > claims.scope.max_access {
                    return Err(KernelError::eperm(format!(
                        "requested access_mode {:?} exceeds grant ceiling {:?}",
                        req.access_mode, claims.scope.max_access
                    )));
                }
                let mut depth: u8 = 0;
                let mut cursor = req.parent;
                while let Some(parent_inst) = cursor {
                    depth = depth.saturating_add(1);
                    if depth > claims.budget.max_depth {
                        return Err(KernelError::eperm(format!(
                            "spawn depth {depth} exceeds grant max_depth {}",
                            claims.budget.max_depth
                        )));
                    }
                    cursor = guard.procs.get(&parent_inst).and_then(|p| p.view.parent);
                }
                let active_in_session = guard
                    .procs
                    .values()
                    .filter(|p| {
                        p.view.session_id == req.session_id && !p.view.state.is_terminal()
                    })
                    .count();
                if active_in_session >= usize::from(claims.budget.max_concurrent_children) {
                    return Err(KernelError::eperm(format!(
                        "active procs ({active_in_session}) reached grant max_concurrent_children ({})",
                        claims.budget.max_concurrent_children
                    )));
                }
                let total_spawns = guard
                    .grant_spawn_counts
                    .get(&claims.id)
                    .copied()
                    .unwrap_or(0);
                if total_spawns >= claims.budget.max_total_spawns {
                    return Err(KernelError::eperm(format!(
                        "grant max_total_spawns ({}) exhausted",
                        claims.budget.max_total_spawns
                    )));
                }
            }
            session
        };
        if session.status == SessionStatus::Deleted {
            return Err(KernelError::eperm("cannot spawn inside deleted session"));
        }

        let cwd: PathBuf = match req.cwd {
            Some(ref path) => {
                let canon = std::fs::canonicalize(path)
                    .map_err(|e| KernelError::enoent(format!("invalid cwd: {e}")))?;
                if !session.fs_scope.mounts.is_empty() {
                    session.fs_scope.check_path(&canon, false)?;
                }
                canon
            }
            None => {
                if !session.fs_scope.cwd.as_os_str().is_empty() {
                    session.fs_scope.cwd.clone()
                } else {
                    std::env::current_dir()
                        .map_err(|e| KernelError::einternal(e.to_string()))?
                }
            }
        };
        if let Some(claims) = &caller.grant_claims
            && let Some(grant_fs) = &claims.scope.fs_scope
            && !grant_fs.mounts.is_empty()
        {
            grant_fs.check_path(&cwd, false)?;
        }

        let instance = ProcInstance {
            proc_id: ProcId(rand::random()),
            instance_gen: 1,
        };
        let mut kernel_env = vec![
            ("OCTOII_PROC", instance.proc_id.to_string()),
            ("OCTOII_SESSION", req.session_id.to_string()),
            ("OCTOII_NODE", self.node.node_id().to_string()),
            (
                "OCTOII_SOCK",
                self.node.socket_path().to_string_lossy().into_owned(),
            ),
        ];
        if let Some(proxy_addr) = self.vault_proxy_addr() {
            kernel_env.push(("OCTOII_VAULT_PROXY", proxy_addr));
        }

        enum SpawnedBackend {
            Pty {
                handle: TermHandle,
                pid: u32,
                pgid: Option<u32>,
                pump_stream: Box<PtyAttachment>,
                pipeline: Arc<StdMutex<PtyPipeline>>,
                stream_tx: broadcast::Sender<TerminalStreamEvent>,
            },
            Pipe {
                handle: Arc<PipeHandle>,
                pid: u32,
                pgid: u32,
                exit_rx: watch::Receiver<Option<Option<i32>>>,
            },
        }

        let spawned = match req.io {
            ProcIo::Pty => {
                let mut spec = build_spawn_spec(
                    &req.program,
                    &req.args,
                    &cwd,
                    req.size,
                    &req.env,
                    req.sandboxed,
                )
                .map_err(|e| KernelError::eperm(e.to_string()))?;
                for (k, v) in kernel_env {
                    spec.env.insert(k.into(), v.into());
                }
                if req.sandboxed {
                    self.runtime
                        .register_sandboxed_pty(instance.proc_id, env!("CARGO_PKG_VERSION"));
                } else {
                    for (k, v) in self
                        .runtime
                        .register_pty(instance.proc_id, env!("CARGO_PKG_VERSION"))
                    {
                        spec.env.insert(k.into(), v.into());
                    }
                }

                let spawned = {
                    let mut pty = self.pty.lock().await;
                    pty.spawn(spec).await
                };
                let (_term_id, handle) = match spawned {
                    Ok(pair) => pair,
                    Err(err) => {
                        self.runtime.remove_proc(instance.proc_id);
                        return Err(KernelError::einternal(format!("PTY spawn failed: {err}")));
                    }
                };
                let pump_stream = match handle.attach(ViewerId(0), ViewerRole::Observer).await {
                    Ok(att) => att,
                    Err(err) => {
                        self.runtime.remove_proc(instance.proc_id);
                        return Err(KernelError::einternal(format!(
                            "internal PTY pump attach failed: {err}"
                        )));
                    }
                };
                let pipeline = self
                    .runtime
                    .pty_pipeline(instance.proc_id)
                    .ok_or_else(|| KernelError::einternal("missing registered PTY pipeline"))?;
                let (stream_tx, _) = broadcast::channel(512);
                let info = handle.info();
                SpawnedBackend::Pty {
                    handle,
                    pid: info.identity.pid,
                    pgid: u32::try_from(info.identity.pgid).ok(),
                    pump_stream: Box::new(pump_stream),
                    pipeline,
                    stream_tx,
                }
            }
            ProcIo::Pipe => {
                let (handle, pid, pgid, exit_rx) = PipeHandle::spawn_with_kernel_env(
                    &req.program,
                    &req.args,
                    &cwd,
                    &req.env,
                    &kernel_env,
                    req.sandboxed,
                )
                .map_err(|err| match err.kind() {
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::PermissionDenied => {
                        KernelError::eperm(err.to_string())
                    }
                    _ => KernelError::einternal(format!("pipe spawn failed: {err}")),
                })?;
                SpawnedBackend::Pipe {
                    handle,
                    pid,
                    pgid,
                    exit_rx,
                }
            }
        };

        let (pid, pgid, backend, stream_tx_opt) = match &spawned {
            SpawnedBackend::Pty {
                handle,
                pid,
                pgid,
                stream_tx,
                ..
            } => (
                *pid,
                *pgid,
                ProcBackend::Pty(handle.clone()),
                Some(stream_tx.clone()),
            ),
            SpawnedBackend::Pipe {
                handle, pid, pgid, ..
            } => (
                *pid,
                Some(*pgid),
                ProcBackend::Pipe(Arc::clone(handle)),
                None,
            ),
        };

        let now = self.clock.now_ms();
        let view = ProcView {
            instance,
            session_id: req.session_id,
            node_id: self.node.node_id(),
            program: req.program,
            args: req.args,
            cwd,
            pid: Some(pid),
            pgid,
            access_mode: req.access_mode,
            parent: req.parent,
            parent_exit_policy: req.parent_exit_policy,
            state: ProcStateView::Running,
            activity: ProcActivity::Idle,
            created_ms: now,
            exited_ms: None,
            io: req.io,
        };

        {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            guard.procs.insert(
                instance,
                LiveProc {
                    view: view.clone(),
                    backend,
                    stream_tx: stream_tx_opt,
                    stopping_by_caller: false,
                },
            );
            if let Some(claims) = &caller.grant_claims {
                let count = guard.grant_spawn_counts.entry(claims.id).or_insert(0);
                *count = count.saturating_add(1);
            }
            if let Some(key) = idem_key {
                record_idem(&mut guard.spawn_idem, key, view.clone());
            }
        }
        let _ = self.proc_events.send(view.clone());
        self.runtime.events().publish(
            now,
            actor,
            Some(view.session_id),
            KernelEventKind::ProcStarted {
                instance,
                session_id: view.session_id,
                program: view.program.clone(),
            },
        );
        match spawned {
            SpawnedBackend::Pty {
                handle,
                pump_stream,
                pipeline,
                stream_tx,
                ..
            } => {
                self.spawn_pty_pump(
                    instance,
                    view.session_id,
                    handle,
                    *pump_stream,
                    pipeline,
                    stream_tx,
                );
                let kernel = self.clone();
                let sid = view.session_id;
                tokio::spawn(async move {
                    kernel.drain_queue_for_proc(sid, instance).await;
                });
            }
            SpawnedBackend::Pipe {
                handle, exit_rx, ..
            } => {
                self.spawn_pipe_exit_watcher(instance, handle, exit_rx);
            }
        }
        Ok(view)
    }

    /// Always-on headless per-PTY output pump: continuously runs the 4-bucket OSC filter,
    /// answers Bucket A queries locally (even with 0 clients attached), projects OSC 7501/7577/
    /// 7901/133 into `EventBus` & `ProcView.activity`, triggers background queue draining,
    /// and fans out clean batched `TerminalStreamEvent`s to all attached clients.
    fn spawn_pty_pump(
        &self,
        instance: ProcInstance,
        session_id: SessionId,
        handle: TermHandle,
        mut pump_stream: PtyAttachment,
        pipeline: Arc<StdMutex<PtyPipeline>>,
        stream_tx: broadcast::Sender<TerminalStreamEvent>,
    ) {
        let kernel = self.clone();
        let pump_gen = pump_stream.attachment_gen;
        tokio::spawn(async move {
            let mut lifecycle_rx = handle.subscribe_events();
            let mut exited_info: Option<Option<i32>> = match handle.info().state {
                TermState::Exited(exit) => Some(exit.code),
                _ => None,
            };

            let process_bytes = |raw: &[u8], now_ms: u64| -> (Vec<u8>, bool) {
                let mut local_replies = Vec::new();
                let mut should_drain_queue = false;
                let Ok(mut guard) = pipeline.lock() else {
                    return (local_replies, false);
                };
                let was_alt = guard.in_alt_screen();
                let (processed, encoded) = guard.feed(raw, now_ms);
                let now_alt = guard.in_alt_screen();
                drop(guard);

                if was_alt && !now_alt {
                    should_drain_queue = true;
                }
                if let Some(frame) = encoded {
                    let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                }
                for ev in &processed.events {
                    let _ = stream_tx.send(TerminalStreamEvent::OscEvent(ev.clone()));
                    match ev {
                        StreamEvent::Osc7501(st) => {
                            let activity = map_osc7501_activity(st);
                            if matches!(st.state, Osc7501State::Idle | Osc7501State::Clear) {
                                should_drain_queue = true;
                            }
                            kernel.update_proc_activity(instance, session_id, activity);
                        }
                        StreamEvent::Osc133(sh) => {
                            if matches!(
                                sh.kind,
                                Osc133Kind::PromptStart | Osc133Kind::CommandFinished
                            ) {
                                should_drain_queue = true;
                                kernel.update_proc_activity(
                                    instance,
                                    session_id,
                                    ProcActivity::Idle,
                                );
                            }
                        }
                        StreamEvent::Osc7577(anchor) => {
                            let tool = anchor
                                .fields
                                .get("tool")
                                .or(anchor.cmd.as_ref())
                                .or_else(|| anchor.fields.get("app"))
                                .cloned()
                                .unwrap_or_default();
                            let resume_id = anchor
                                .id
                                .as_ref()
                                .or_else(|| anchor.fields.get("resume_id"))
                                .cloned()
                                .unwrap_or_default();
                            if !tool.is_empty() || !resume_id.is_empty() {
                                kernel.runtime.events().publish(
                                    now_ms,
                                    kernel.node.root_actor(),
                                    Some(session_id),
                                    KernelEventKind::ProcResumeUpdated {
                                        instance,
                                        session_id,
                                        tool,
                                        resume_id,
                                    },
                                );
                            }
                        }
                        _ => {}
                    }
                }
                for (msg, _outcome) in &processed.signed_messages {
                    let op = match msg.op {
                        Osc7901Op::Upsert => "upsert".to_string(),
                        Osc7901Op::Delete => "delete".to_string(),
                    };
                    kernel.runtime.events().publish(
                        now_ms,
                        kernel.node.root_actor(),
                        Some(session_id),
                        KernelEventKind::Osc7901Message {
                            instance,
                            session_id,
                            message_id: msg.id.clone(),
                            op,
                            to: msg.to.clone(),
                            body: msg.body.clone(),
                            body_ref: msg.body_ref.clone(),
                        },
                    );
                }
                local_replies = processed.local_replies;
                (local_replies, should_drain_queue)
            };

            loop {
                if let Some(code) = exited_info {
                    while let Ok(Some(AttachFrame::Data { bytes, .. })) = tokio::time::timeout(
                        Duration::from_millis(20),
                        pump_stream.next_frame(),
                    )
                    .await
                    {
                        let _ = process_bytes(&bytes, kernel.clock.now_ms());
                    }
                    if let Ok(mut guard) = pipeline.lock()
                        && let Some(frame) = guard.flush_now(kernel.clock.now_ms())
                    {
                        let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                    }
                    let reason = code.map(ExitReason::Code).unwrap_or(ExitReason::Lost);
                    let _ = stream_tx.send(TerminalStreamEvent::Exited { code, reason });
                    let _ = handle.detach(ViewerId(0), pump_gen).await;
                    kernel.record_proc_exit(instance, code, reason);
                    break;
                }

                let now_ms = kernel.clock.now_ms();
                let pending_deadline = pipeline.lock().ok().and_then(|g| g.next_deadline_ms());
                enum PumpTick {
                    Frame(Option<AttachFrame>),
                    Flush(u64),
                    Exited(Option<i32>),
                    Ignore,
                }
                let tick = if let Some(deadline) = pending_deadline {
                    let wait_ms = deadline.saturating_sub(now_ms).clamp(1, 50);
                    tokio::select! {
                        biased;
                        frame = pump_stream.next_frame() => PumpTick::Frame(frame),
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => PumpTick::Flush(deadline),
                        ev = lifecycle_rx.recv() => match ev {
                            Ok(EngineEvent::Lifecycle(TermState::Exited(exit))) => PumpTick::Exited(exit.code),
                            _ => PumpTick::Ignore,
                        },
                    }
                } else {
                    tokio::select! {
                        biased;
                        frame = pump_stream.next_frame() => PumpTick::Frame(frame),
                        ev = lifecycle_rx.recv() => match ev {
                            Ok(EngineEvent::Lifecycle(TermState::Exited(exit))) => PumpTick::Exited(exit.code),
                            _ => PumpTick::Ignore,
                        },
                    }
                };

                match tick {
                    PumpTick::Ignore => continue,
                    PumpTick::Exited(code) => {
                        exited_info = Some(code);
                    }
                    PumpTick::Flush(deadline) => {
                        let flush_now_ms = kernel.clock.now_ms().max(deadline);
                        if let Ok(mut guard) = pipeline.lock()
                            && let Some(frame) = guard.poll_flush(flush_now_ms)
                        {
                            let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                        }
                    }
                    PumpTick::Frame(None) => {
                        let code = match handle.info().state {
                            TermState::Exited(exit) => exit.code,
                            _ => None,
                        };
                        exited_info = Some(code);
                    }
                    PumpTick::Frame(Some(AttachFrame::Data { bytes, .. })) => {
                        let (local_replies, should_drain) =
                            process_bytes(&bytes, kernel.clock.now_ms());
                        if !local_replies.is_empty() {
                            let _ = handle.write_query_response(local_replies).await;
                        }
                        if should_drain {
                            let k = kernel.clone();
                            tokio::spawn(async move {
                                k.drain_queue_for_proc(session_id, instance).await;
                            });
                        }
                    }
                    PumpTick::Frame(Some(AttachFrame::ResyncRequired)) => {
                        if let Ok(mut guard) = pipeline.lock()
                            && let Some(frame) = guard.flush_now(kernel.clock.now_ms())
                        {
                            let _ = stream_tx.send(TerminalStreamEvent::Output(frame));
                        }
                    }
                }
            }
        });
    }

    fn update_proc_activity(
        &self,
        instance: ProcInstance,
        session_id: SessionId,
        activity: ProcActivity,
    ) {
        let now = self.clock.now_ms();
        let changed = {
            let Ok(mut guard) = self.store.lock() else {
                return;
            };
            let Some(live) = guard.procs.get_mut(&instance) else {
                return;
            };
            if live.view.activity == activity {
                false
            } else {
                live.view.activity = activity.clone();
                true
            }
        };
        if changed {
            self.runtime.events().publish(
                now,
                self.node.root_actor(),
                Some(session_id),
                KernelEventKind::ProcActivity {
                    instance,
                    session_id,
                    activity,
                },
            );
        }
    }

    fn spawn_pipe_exit_watcher(
        &self,
        instance: ProcInstance,
        handle: Arc<PipeHandle>,
        mut exit_rx: watch::Receiver<Option<Option<i32>>>,
    ) {
        let kernel = self.clone();
        tokio::spawn(async move {
            loop {
                if let Some(code) = *exit_rx.borrow_and_update() {
                    let reason = code
                        .map(ExitReason::Code)
                        .or_else(|| handle.exit_signal().map(ExitReason::Signal))
                        .unwrap_or(ExitReason::Lost);
                    kernel.record_proc_exit(instance, code, reason);
                    break;
                }
                if exit_rx.changed().await.is_err() {
                    let code = exit_rx.borrow().flatten();
                    let reason = code
                        .map(ExitReason::Code)
                        .or_else(|| handle.exit_signal().map(ExitReason::Signal))
                        .unwrap_or(ExitReason::Lost);
                    kernel.record_proc_exit(instance, code, reason);
                    break;
                }
            }
        });
    }

    fn record_proc_exit(&self, instance: ProcInstance, code: Option<i32>, reason: ExitReason) {
        let now = self.clock.now_ms();
        let mut to_cascade = Vec::new();
        let (updated, effective_reason) = {
            let Ok(mut guard) = self.store.lock() else {
                return;
            };
            let Some(live) = guard.procs.get_mut(&instance) else {
                return;
            };
            if live.view.state.is_terminal() {
                return;
            }
            let effective_reason = if live.stopping_by_caller {
                ExitReason::StoppedByCaller
            } else {
                reason
            };
            live.view.state = ProcStateView::Exited {
                code,
                reason: effective_reason,
            };
            live.view.exited_ms = Some(now);
            let snapshot = live.view.clone();
            for (&child_inst, child) in &guard.procs {
                if child.view.parent == Some(instance)
                    && child.view.parent_exit_policy == ParentExitPolicy::CascadeStop
                    && !child.view.state.is_terminal()
                {
                    to_cascade.push(child_inst);
                }
            }
            (snapshot, effective_reason)
        };
        self.runtime.remove_proc(instance.proc_id);
        self.runtime.events().publish(
            now,
            self.node.root_actor(),
            Some(updated.session_id),
            KernelEventKind::ProcExited {
                instance,
                session_id: updated.session_id,
                code,
                reason: effective_reason,
            },
        );
        let _ = self.proc_events.send(updated);
        if !to_cascade.is_empty() {
            let kernel = self.clone();
            tokio::spawn(async move {
                for child in to_cascade {
                    let _ = kernel.stop_proc(child, StopSignal::Terminate, true).await;
                }
            });
        }
    }

    async fn stop_proc(
        &self,
        target: ProcInstance,
        signal: StopSignal,
        cascade: bool,
    ) -> Result<Vec<ProcInstance>, KernelError> {
        let targets: Vec<(ProcInstance, ProcBackend, bool)> = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            if !guard.procs.contains_key(&target) {
                return Err(KernelError::enoent(format!(
                    "proc {} not found",
                    target.proc_id
                )));
            }
            let mut set = vec![target];
            if cascade {
                let mut i = 0;
                while i < set.len() {
                    let parent = set[i];
                    for (&inst, proc) in &guard.procs {
                        if proc.view.parent == Some(parent) && !set.contains(&inst) {
                            set.push(inst);
                        }
                    }
                    i += 1;
                }
            }
            let mark_caller_stop = signal != StopSignal::Interrupt;
            set.into_iter()
                .filter_map(|inst| {
                    guard.procs.get_mut(&inst).map(|p| {
                        let is_terminal = p.view.state.is_terminal();
                        if mark_caller_stop && !is_terminal {
                            p.stopping_by_caller = true;
                        }
                        (inst, p.backend.clone(), is_terminal)
                    })
                })
                .collect()
        };

        if signal == StopSignal::Interrupt {
            let mut signaled = Vec::new();
            for (inst, backend, is_terminal) in targets {
                if is_terminal {
                    if inst == target {
                        return Err(KernelError::ebusy("cannot interrupt exited proc"));
                    }
                    continue;
                }
                match backend {
                    ProcBackend::Pty(handle) => {
                        match handle
                            .interrupt(ControlPrincipal::authorized_by_host())
                            .await
                        {
                            Ok(()) => signaled.push(inst),
                            Err(octoii_term::TermError::Rejected(_)) => {
                                if inst == target {
                                    return Err(KernelError::ebusy("cannot interrupt exited proc"));
                                }
                            }
                            Err(err) => {
                                if inst == target {
                                    return Err(KernelError::einternal(format!(
                                        "failed to interrupt proc {}: {err}",
                                        inst.proc_id
                                    )));
                                }
                            }
                        }
                    }
                    ProcBackend::Pipe(handle) => {
                        if handle.has_exited() {
                            if inst == target {
                                return Err(KernelError::ebusy("cannot interrupt exited proc"));
                            }
                            continue;
                        }
                        let _ = handle.signal(StopSignal::Interrupt).await;
                        signaled.push(inst);
                    }
                }
            }
            return Ok(signaled);
        }

        let grace = match signal {
            StopSignal::Terminate => Duration::from_secs(2),
            StopSignal::Kill => Duration::ZERO,
            StopSignal::Interrupt => unreachable!(),
        };

        let mut stopped = Vec::new();
        for (inst, backend, is_terminal) in targets {
            if is_terminal {
                stopped.push(inst);
                continue;
            }
            let code = match backend {
                ProcBackend::Pty(handle) => match handle
                    .kill(ControlPrincipal::authorized_by_host(), grace)
                    .await
                {
                    Ok(receipt) => receipt.exit.code,
                    Err(_) => None,
                },
                ProcBackend::Pipe(handle) => handle.signal(signal).await,
            };
            self.record_proc_exit(inst, code, ExitReason::StoppedByCaller);
            stopped.push(inst);
        }
        Ok(stopped)
    }

    async fn read_proc(
        &self,
        target: ProcInstance,
        history_lines: u16,
    ) -> Result<ProcReadSnapshot, KernelError> {
        let handle = self.proc_pty_handle(target)?;
        let clamped_history = usize::from(history_lines.min(MAX_READ_HISTORY_LINES));
        let screen = tokio::task::spawn_blocking(move || handle.read_screen(clamped_history))
            .await
            .map_err(|e| KernelError::einternal(e.to_string()))?;

        let (last_resume_tool, last_resume_id) = self
            .runtime
            .pty_pipeline(target.proc_id)
            .and_then(|pipe| pipe.lock().ok().and_then(|g| g.last_resume()))
            .map(|(tool, id)| ((!tool.is_empty()).then_some(tool), (!id.is_empty()).then_some(id)))
            .unwrap_or((None, None));

        Ok(ProcReadSnapshot {
            target,
            cols: screen.cols,
            rows: screen.rows,
            in_alt_screen: screen.alt_screen,
            visible_text: screen.visible_text,
            history_tail: screen.history_tail,
            last_resume_tool,
            last_resume_id,
        })
    }

    async fn grep_proc(
        &self,
        target: ProcInstance,
        query: GrepQuery,
    ) -> Result<Vec<GrepMatch>, KernelError> {
        // Validate & compile regex up front so malformed patterns fail fast without blocking pool.
        let _ = crate::grep::compile_grep_regex(&query)?;
        let handle = self.proc_pty_handle(target)?;

        tokio::task::spawn_blocking(move || {
            let mut before_line = u64::MAX;
            let mut scanned_lines = 0usize;
            let mut pages = Vec::new();
            let mut next_visible_line_base: u64 = 0;

            loop {
                let remaining = MAX_GREP_SCAN_LINES.saturating_sub(scanned_lines);
                if remaining == 0 {
                    break;
                }
                let page = handle.fetch_scrollback(before_line, remaining.min(GREP_PAGE_SIZE));
                if page.lines.is_empty() {
                    break;
                }
                if pages.is_empty()
                    && let Some(last) = page.lines.last()
                {
                    next_visible_line_base = last.line.saturating_add(1);
                }
                scanned_lines = scanned_lines.saturating_add(page.lines.len());
                let next = page.next_before;
                pages.push(page);
                match next {
                    Some(next_before) if next_before < before_line => {
                        before_line = next_before;
                    }
                    _ => break,
                }
            }

            let mut lines: Vec<(u64, String)> = Vec::with_capacity(scanned_lines + 64);
            for page in pages.into_iter().rev() {
                for line in page.lines {
                    lines.push((line.line, line.text));
                }
            }
            let screen = handle.read_screen(0);
            for (offset, text) in screen.visible_text.lines().enumerate() {
                lines.push((
                    next_visible_line_base.saturating_add(offset as u64),
                    text.to_string(),
                ));
            }

            crate::grep::grep_lines(&lines, &query)
        })
        .await
        .map_err(|e| KernelError::einternal(e.to_string()))?
    }

    fn pause_or_resume_proc(
        &self,
        target: ProcInstance,
        pause: bool,
        actor: ActorId,
    ) -> Result<(), KernelError> {
        let now = self.clock.now_ms();
        let mut guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let live = guard
            .procs
            .get_mut(&target)
            .ok_or_else(|| KernelError::enoent(format!("proc {} not found", target.proc_id)))?;
        if live.view.state.is_terminal() {
            return Err(KernelError::ebusy("cannot signal exited proc"));
        }
        let pgid = live
            .view
            .pgid
            .ok_or_else(|| KernelError::einternal("proc has no valid pgid"))?;
        let activity = if pause {
            process_control::pause_process_group(pgid)?;
            live.view.state = ProcStateView::Paused;
            let act = ProcActivity::Blocked {
                kind: BlockedKind::ResourcePaused,
                summary: "paused by caller".to_string(),
            };
            live.view.activity = act.clone();
            act
        } else {
            process_control::resume_process_group(pgid)?;
            live.view.state = ProcStateView::Running;
            live.view.activity = ProcActivity::Idle;
            ProcActivity::Idle
        };
        let session_id = live.view.session_id;
        let snapshot = live.view.clone();
        drop(guard);
        self.runtime.events().publish(
            now,
            actor,
            Some(session_id),
            KernelEventKind::ProcActivity {
                instance: target,
                session_id,
                activity,
            },
        );
        let _ = self.proc_events.send(snapshot);
        Ok(())
    }

    async fn wait_procs(
        &self,
        waiter: Option<ProcId>,
        targets: Vec<ProcInstance>,
        timeout_ms: Option<u64>,
    ) -> Result<ProcView, KernelError> {
        if targets.is_empty() {
            return Err(KernelError::enoent("proc.wait requires at least one target"));
        }
        let _lease = match waiter {
            Some(waiter_id) => Some(
                self.runtime
                    .register_wait(waiter_id, targets.iter().map(|t| t.proc_id))?,
            ),
            None => None,
        };
        let mut rx = self.proc_events.subscribe();
        {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            for target in &targets {
                let proc = guard.procs.get(target).ok_or_else(|| {
                    KernelError::enoent(format!("proc {} not found", target.proc_id))
                })?;
                if proc.view.state.is_terminal() {
                    return Ok(proc.view.clone());
                }
            }
        }

        let wait_fut = async {
            loop {
                match rx.recv().await {
                    Ok(view) if targets.contains(&view.instance) && view.state.is_terminal() => {
                        return Ok(view);
                    }
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let guard = self
                            .store
                            .lock()
                            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
                        for target in &targets {
                            if let Some(proc) = guard.procs.get(target)
                                && proc.view.state.is_terminal()
                            {
                                return Ok(proc.view.clone());
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(KernelError::einternal("proc event bus closed"));
                    }
                }
            }
        };

        match timeout_ms {
            Some(ms) => tokio::time::timeout(Duration::from_millis(ms), wait_fut)
                .await
                .map_err(|_| KernelError::etimedout("proc.wait timed out"))?,
            None => wait_fut.await,
        }
    }

    async fn attach_terminal(
        &self,
        target: ProcInstance,
        role: TerminalRole,
        initial_size: Option<PtySize>,
    ) -> Result<DispatchOutcome, KernelError> {
        let (handle, stream_rx) = {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            let live = guard.procs.get(&target).ok_or_else(|| {
                KernelError::enoent(format!("proc {} not found", target.proc_id))
            })?;
            let handle = match &live.backend {
                ProcBackend::Pty(h) => h.clone(),
                ProcBackend::Pipe(_) => {
                    return Err(KernelError::eperm("operation requires PTY proc"));
                }
            };
            let rx = live
                .stream_tx
                .as_ref()
                .ok_or_else(|| KernelError::einternal("missing PTY stream broadcaster"))?
                .subscribe();
            (handle, rx)
        };
        let attachment_id =
            TerminalAttachmentId(self.next_attachment_id.fetch_add(1, Ordering::Relaxed));
        let viewer = ViewerId(attachment_id.0);
        let viewer_role = match role {
            TerminalRole::Observer => ViewerRole::Observer,
            TerminalRole::Controller => ViewerRole::Controller,
        };
        let pty_stream = handle
            .attach(viewer, viewer_role)
            .await
            .map_err(|e| KernelError::einternal(format!("PTY attach failed: {e}")))?;

        let attachment_gen = pty_stream.attachment_gen;
        let owner_epoch = pty_stream.owner_epoch;
        {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            guard.attachments.insert(
                attachment_id,
                AttachmentRecord {
                    target,
                    role,
                    attachment_gen,
                    owner_epoch,
                },
            );
        }

        let current_size = PtySize {
            cols: pty_stream.snapshot.size.cols,
            rows: pty_stream.snapshot.size.rows,
        };
        let size_owner = if role == TerminalRole::Controller
            && let Some(req_size) = initial_size
        {
            let (snap, resized) = self.runtime.claim_size(
                target.proc_id,
                attachment_id,
                true,
                SizeClaimMode::Request,
                req_size,
            )?;
            if resized && let Some(owner) = snap.owner {
                self.apply_pty_size(owner, snap.size, &handle).await?;
            }
            snap
        } else {
            SizeOwnerSnapshot {
                owner: None,
                size_epoch: 0,
                size: current_size,
            }
        };

        let checkpoint = ViewportCheckpoint::build(
            pty_stream.snapshot.stream_offset,
            pty_stream.snapshot.size.cols,
            pty_stream.snapshot.size.rows,
            VtModeBits::default(),
            &pty_stream.snapshot.ansi,
            pty_stream.snapshot.stream_offset > 0,
            0,
        );

        let attached = TerminalAttached {
            target,
            attachment_id,
            role,
            size_owner,
            checkpoint,
        };

        Ok(DispatchOutcome {
            reply: RpcReply::Attached(attached),
            stream: Some(AttachedStream {
                target,
                attachment_id,
                handle,
                stream_rx,
                _pty_attachment: pty_stream,
            }),
            events: None,
        })
    }

    pub async fn detach_terminal(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    ) -> Result<(), KernelError> {
        let handle = self.proc_pty_handle(target)?;
        let rec = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            guard.attachments.remove(&attachment_id)
        };
        let Some(rec) = rec else {
            return Ok(());
        };
        if let Some((snap, true)) = self.runtime.release_size(target.proc_id, attachment_id)
            && let Some(next_owner) = snap.owner
        {
            let _ = self.apply_pty_size(next_owner, snap.size, &handle).await;
        }
        let _ = handle
            .detach(ViewerId(attachment_id.0), rec.attachment_gen)
            .await;
        Ok(())
    }

    async fn apply_pty_size(
        &self,
        owner: TerminalAttachmentId,
        size: PtySize,
        handle: &TermHandle,
    ) -> Result<(), KernelError> {
        let attachment_gen = {
            let guard = self
                .store
                .lock()
                .map_err(|_| KernelError::einternal("store lock poisoned"))?;
            match guard.attachments.get(&owner) {
                Some(rec) => rec.attachment_gen,
                None => return Ok(()),
            }
        };
        let viewer = ViewerId(owner.0);
        let epoch = handle
            .set_owner(viewer, attachment_gen)
            .await
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        if let Ok(mut guard) = self.store.lock()
            && let Some(rec) = guard.attachments.get_mut(&owner)
        {
            rec.owner_epoch = Some(epoch);
        }
        handle
            .resize(viewer, attachment_gen, epoch, to_term_size(size))
            .await
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        Ok(())
    }

    fn proc_session(&self, target: ProcInstance) -> Result<SessionId, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        guard
            .procs
            .get(&target)
            .map(|p| p.view.session_id)
            .ok_or_else(|| KernelError::enoent(format!("proc {} not found", target.proc_id)))
    }

    fn proc_pty_handle(&self, target: ProcInstance) -> Result<TermHandle, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let live = guard
            .procs
            .get(&target)
            .ok_or_else(|| KernelError::enoent(format!("proc {} not found", target.proc_id)))?;
        match &live.backend {
            ProcBackend::Pty(handle) => Ok(handle.clone()),
            ProcBackend::Pipe(_) => Err(KernelError::eperm("operation requires PTY proc")),
        }
    }

    fn proc_pipe_handle(
        &self,
        target: ProcInstance,
    ) -> Result<(Arc<PipeHandle>, bool), KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let live = guard
            .procs
            .get(&target)
            .ok_or_else(|| KernelError::enoent(format!("proc {} not found", target.proc_id)))?;
        match &live.backend {
            ProcBackend::Pipe(handle) => Ok((Arc::clone(handle), live.view.state.is_terminal())),
            ProcBackend::Pty(_) => Err(KernelError::eperm("operation requires Pipe proc")),
        }
    }

    fn require_attachment(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
    ) -> Result<(TermHandle, AttachmentRecord), KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        let live = guard
            .procs
            .get(&target)
            .ok_or_else(|| KernelError::enoent(format!("proc {} not found", target.proc_id)))?;
        let handle = match &live.backend {
            ProcBackend::Pty(handle) => handle.clone(),
            ProcBackend::Pipe(_) => return Err(KernelError::eperm("operation requires PTY proc")),
        };
        let rec = guard
            .attachments
            .get(&attachment_id)
            .filter(|r| r.target == target)
            .cloned()
            .ok_or_else(|| KernelError::eperm("invalid terminal attachment"))?;
        Ok((handle, rec))
    }

    /// Processes a raw PTY chunk through the per-proc 4-bucket OSC filter and adaptive batcher.
    pub fn process_stream_chunk(
        &self,
        target: ProcInstance,
        raw: &[u8],
    ) -> Vec<TerminalStreamEvent> {
        let now_ms = self.clock.now_ms();
        let mut out = Vec::new();
        if let Some((processed, encoded)) =
            self.runtime.feed_pty_output(target.proc_id, raw, now_ms)
        {
            if let Some(frame) = encoded {
                out.push(TerminalStreamEvent::Output(frame));
            }
            for ev in processed.events {
                out.push(TerminalStreamEvent::OscEvent(ev));
            }
        } else if !raw.is_empty() {
            out.push(TerminalStreamEvent::Output(
                octoii_stream::codec::encode_payload(raw),
            ));
        }
        out
    }
}

#[cfg(target_os = "linux")]
fn sample_compute_pressure() -> (PressureLevel, PressureLevel) {
    pressure::probe_linux_pressure()
}

#[cfg(not(target_os = "linux"))]
fn sample_compute_pressure() -> (PressureLevel, PressureLevel) {
    (PressureLevel::Normal, PressureLevel::Normal)
}

fn map_osc7501_activity(payload: &Osc7501Payload) -> ProcActivity {
    match payload.state {
        Osc7501State::Idle | Osc7501State::Clear => ProcActivity::Idle,
        Osc7501State::Working => ProcActivity::Working {
            progress: payload.progress,
        },
        Osc7501State::Blocked => ProcActivity::Blocked {
            kind: match payload.kind {
                Some(Osc7501Kind::Permission) => BlockedKind::Permission,
                Some(Osc7501Kind::Auth) => BlockedKind::Auth,
                Some(Osc7501Kind::Question) | None => BlockedKind::Question,
            },
            summary: payload
                .msg
                .clone()
                .or_else(|| payload.title.clone())
                .unwrap_or_default(),
        },
        Osc7501State::Done => ProcActivity::Done,
        Osc7501State::Error => ProcActivity::Error {
            summary: payload
                .msg
                .clone()
                .or_else(|| payload.title.clone())
                .unwrap_or_default(),
        },
    }
}

fn record_idem<T>(map: &mut BTreeMap<String, T>, key: String, value: T) {
    if map.len() >= MAX_IDEMPOTENCY_ENTRIES {
        map.clear();
    }
    map.insert(key, value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{
        AccessMode, FsScope, GrantBudget, GrantClaims, GrantId, GrantScope, KernelErrorCode,
        NetScope,
    };
    use octoii_runtime::{Clock, LocalNode};

    #[tokio::test]
    async fn artifact_put_quota_dedup_corruption_detection_and_restart_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let node = LocalNode::open(dir.path().join("node")).unwrap();
        let clock = Clock::fixed(42_000);
        let kernel = Microkernel::new(node.clone(), clock.clone()).unwrap();

        let scope = FsScope::empty(dir.path().to_path_buf()).unwrap();
        let sess_a = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::SessionCreate {
                    title: "a".to_string(),
                    fs_scope: scope.clone(),
                    tags: vec![],
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::Session(s) => s,
            other => panic!("unexpected reply: {other:?}"),
        };
        let sess_b = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::SessionCreate {
                    title: "b".to_string(),
                    fs_scope: scope,
                    tags: vec![],
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::Session(s) => s,
            other => panic!("unexpected reply: {other:?}"),
        };

        // 1. Deleted session rejects ArtifactPut with EPERM, missing session returns ENOENT.
        kernel
            .dispatch(
                true,
                &[],
                RpcCall::SessionUpdateState {
                    session_id: sess_b.id,
                    expected_rev: 1,
                    status: SessionStatus::Deleted,
                },
            )
            .await
            .unwrap();
        let err_deleted = kernel
            .dispatch(
                true,
                &[],
                RpcCall::ArtifactPut {
                    session_id: sess_b.id,
                    mime: "text/plain".to_string(),
                    name: None,
                    bytes: b"hi".to_vec(),
                    idempotency_key: None,
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_deleted.code, KernelErrorCode::Eperm);

        let err_missing = kernel
            .dispatch(
                true,
                &[],
                RpcCall::ArtifactPut {
                    session_id: SessionId([0x99; 16]),
                    mime: "text/plain".to_string(),
                    name: None,
                    bytes: b"hi".to_vec(),
                    idempotency_key: None,
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_missing.code, KernelErrorCode::Enoent);

        // 2. Fill 32 MiB session quota with 16 distinct 2 MiB chunks; 17th fails with ENOSPC,
        //    while re-uploading an existing chunk still deduplicates cleanly!
        let mut last_meta = None;
        for i in 0u8..16 {
            let chunk = vec![i; MAX_ARTIFACT_BYTES];
            let meta = match kernel
                .dispatch(
                    true,
                    &[],
                    RpcCall::ArtifactPut {
                        session_id: sess_a.id,
                        mime: "application/octet-stream".to_string(),
                        name: Some(format!("chunk-{i}.bin")),
                        bytes: chunk,
                        idempotency_key: Some(format!("idem-{i}")),
                    },
                )
                .await
                .unwrap()
                .reply
            {
                RpcReply::ArtifactMeta(m) => m,
                other => panic!("unexpected reply: {other:?}"),
            };
            last_meta = Some(meta);
        }
        let quota_err = kernel
            .dispatch(
                true,
                &[],
                RpcCall::ArtifactPut {
                    session_id: sess_a.id,
                    mime: "application/octet-stream".to_string(),
                    name: None,
                    bytes: vec![0xff; 1],
                    idempotency_key: None,
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(quota_err.code, KernelErrorCode::Enospc);

        // Same content (without idempotency_key) still deduplicates at full quota.
        let dedup_meta = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::ArtifactPut {
                    session_id: sess_a.id,
                    mime: "application/octet-stream".to_string(),
                    name: Some("different-name".to_string()),
                    bytes: vec![15u8; MAX_ARTIFACT_BYTES],
                    idempotency_key: None,
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::ArtifactMeta(m) => m,
            other => panic!("unexpected reply: {other:?}"),
        };
        assert_eq!(Some(dedup_meta), last_meta);

        // 3. Idempotency key returns cached ArtifactMeta.
        let idem_meta = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::ArtifactPut {
                    session_id: sess_a.id,
                    mime: "text/plain".to_string(),
                    name: None,
                    bytes: b"ignored".to_vec(),
                    idempotency_key: Some("idem-0".to_string()),
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::ArtifactMeta(m) => m,
            other => panic!("unexpected reply: {other:?}"),
        };
        assert_eq!(idem_meta.size_bytes, MAX_ARTIFACT_BYTES as u64);

        // 4. Restart kernel and verify metadata recovery + secondary blake3 corruption detection.
        let target_hash = idem_meta.hash_hex.clone();
        drop(kernel);
        let restarted = Microkernel::new(node.clone(), clock).unwrap();
        let listed = match restarted
            .dispatch(true, &[], RpcCall::ArtifactList { session_id: sess_a.id })
            .await
            .unwrap()
            .reply
        {
            RpcReply::Artifacts(list) => list,
            other => panic!("unexpected reply: {other:?}"),
        };
        assert_eq!(listed.len(), 16);

        // Read-only grant cannot call ArtifactPut.
        let ro_actor = ActorId([0x77; 32]);
        let ro_grant = SignedGrant::sign(
            GrantClaims {
                id: GrantId([0x31; 16]),
                issuer: node.root_actor(),
                subject: ro_actor,
                parent_grant_id: None,
                caps: Caps::READ,
                scope: GrantScope {
                    sessions: Some([sess_a.id].into_iter().collect()),
                    allowed_nodes: Some([node.node_id()].into_iter().collect()),
                    max_access: AccessMode::ReadOnly,
                    net_scope: NetScope::None,
                    fs_scope: None,
                    allowed_secrets: Default::default(),
                },
                budget: GrantBudget::default(),
                issued_ms: 40_000,
                expires_ms: Some(90_000),
            },
            node.signer(),
        )
        .unwrap();
        let perm_err = restarted
            .dispatch(
                false,
                &[ro_grant],
                RpcCall::ArtifactPut {
                    session_id: sess_a.id,
                    mime: "text/plain".to_string(),
                    name: None,
                    bytes: b"x".to_vec(),
                    idempotency_key: None,
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(perm_err.code, KernelErrorCode::Eperm);

        // Corrupt the .blob on disk and verify ArtifactGet returns EINTERNAL.
        let blob_path = node
            .storage_dir()
            .join("artifacts")
            .join(format!("{target_hash}.blob"));
        std::fs::write(&blob_path, vec![0xee; MAX_ARTIFACT_BYTES]).unwrap();
        let corrupt_err = restarted
            .dispatch(
                true,
                &[],
                RpcCall::ArtifactGet {
                    session_id: sess_a.id,
                    hash_hex: target_hash,
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(corrupt_err.code, KernelErrorCode::Einternal);
    }

    #[test]
    fn can_deliver_to_pty_respects_alt_screen_osc7501_idle_and_mode_2004() {
        let dir = tempfile::tempdir().unwrap();
        let node = LocalNode::open(dir.path().join("node")).unwrap();
        let kernel = Microkernel::new(node, Clock::fixed(10_000)).unwrap();

        let p1 = ProcId([0xaa; 16]);
        let p_unregistered = ProcId([0xbb; 16]);

        // Unregistered/sandboxed proc defaults to (allowed=true, bracketed_paste=false).
        assert_eq!(kernel.can_deliver_to_pty(p_unregistered), (true, false));

        let _ = kernel.runtime().register_pty(p1, "0.0.1");
        assert_eq!(kernel.can_deliver_to_pty(p1), (true, false));

        // Enter Alt-Screen (?1049h) -> paused!
        let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?1049h", 100);
        assert_eq!(kernel.can_deliver_to_pty(p1), (false, false));

        // Enable Mode 2004 (?2004h) while in Alt-Screen -> still paused, bracketed_paste=true.
        let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?2004h", 101);
        assert_eq!(kernel.can_deliver_to_pty(p1), (false, true));

        // Explicit OSC 7501 state=idle allows delivery even inside Alt-Screen!
        let _ = kernel
            .runtime()
            .feed_pty_output(p1, b"\x1b]7501;state=idle\x07", 102);
        assert_eq!(kernel.can_deliver_to_pty(p1), (true, true));

        // Moving back to OSC 7501 state=working pauses delivery again in Alt-Screen.
        let _ = kernel
            .runtime()
            .feed_pty_output(p1, b"\x1b]7501;state=working\x07", 103);
        assert_eq!(kernel.can_deliver_to_pty(p1), (false, true));

        // Exiting Alt-Screen (?1049l) unblocks delivery while keeping Mode 2004 enabled.
        let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?1049l", 104);
        assert_eq!(kernel.can_deliver_to_pty(p1), (true, true));

        // Disabling Mode 2004 (?2004l) clears bracketed_paste.
        let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?2004l", 105);
        assert_eq!(kernel.can_deliver_to_pty(p1), (true, false));
    }

    #[tokio::test]
    async fn proc_send_enforces_limits_sanitization_auth_and_cancel_clear_states() {
        let dir = tempfile::tempdir().unwrap();
        let node = LocalNode::open(dir.path().join("node")).unwrap();
        let kernel = Microkernel::new(node.clone(), Clock::fixed(50_000)).unwrap();

        let scope = FsScope::empty(dir.path().to_path_buf()).unwrap();
        let sess = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::SessionCreate {
                    title: "q-test".to_string(),
                    fs_scope: scope,
                    tags: vec![],
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::Session(s) => s,
            other => panic!("unexpected reply: {other:?}"),
        };

        // 1. Oversized text (> MAX_QUEUE_TEXT_BYTES) returns ENOSPC.
        let err_big = kernel
            .dispatch(
                true,
                &[],
                RpcCall::ProcSend(SendProcMessageRequest {
                    session_id: sess.id,
                    target: None,
                    text: "x".repeat(MAX_QUEUE_TEXT_BYTES + 1),
                    mode: DeliveryMode::Enqueue,
                    idempotency_key: None,
                    attribute_sender: false,
                }),
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_big.code, KernelErrorCode::Enospc);

        // 2. Text that becomes empty after sanitization returns EPERM.
        let err_empty = kernel
            .dispatch(
                true,
                &[],
                RpcCall::ProcSend(SendProcMessageRequest {
                    session_id: sess.id,
                    target: None,
                    text: "\x1b[31m\x1b]7901;evil\x07\x00".to_string(),
                    mode: DeliveryMode::Enqueue,
                    idempotency_key: None,
                    attribute_sender: false,
                }),
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_empty.code, KernelErrorCode::Eperm);

        // 3. Read-only grant cannot send/cancel/clear, but can list.
        let ro_grant = SignedGrant::sign(
            GrantClaims {
                id: GrantId([0x61; 16]),
                issuer: node.root_actor(),
                subject: ActorId([0x62; 32]),
                parent_grant_id: None,
                caps: Caps::READ,
                scope: GrantScope {
                    sessions: Some([sess.id].into_iter().collect()),
                    allowed_nodes: Some([node.node_id()].into_iter().collect()),
                    max_access: AccessMode::ReadOnly,
                    net_scope: NetScope::None,
                    fs_scope: None,
                    allowed_secrets: Default::default(),
                },
                budget: GrantBudget::default(),
                issued_ms: 40_000,
                expires_ms: Some(90_000),
            },
            node.signer(),
        )
        .unwrap();

        let err_ro = kernel
            .dispatch(
                false,
                std::slice::from_ref(&ro_grant),
                RpcCall::ProcSend(SendProcMessageRequest {
                    session_id: sess.id,
                    target: None,
                    text: "blocked".to_string(),
                    mode: DeliveryMode::Enqueue,
                    idempotency_key: None,
                    attribute_sender: false,
                }),
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_ro.code, KernelErrorCode::Eperm);

        // 4. Fill MAX_SESSION_QUEUE_ITEMS (256); 257th Enqueue fails with ENOSPC,
        //    while Coalesce still merges up to MAX_QUEUE_TEXT_BYTES.
        for i in 0..MAX_SESSION_QUEUE_ITEMS {
            kernel
                .dispatch(
                    true,
                    &[],
                    RpcCall::ProcSend(SendProcMessageRequest {
                        session_id: sess.id,
                        target: None,
                        text: format!("msg-{i}"),
                        mode: DeliveryMode::Enqueue,
                        idempotency_key: None,
                        attribute_sender: false,
                    }),
                )
                .await
                .unwrap();
        }
        let err_full = kernel
            .dispatch(
                true,
                &[],
                RpcCall::ProcSend(SendProcMessageRequest {
                    session_id: sess.id,
                    target: None,
                    text: "overflow".to_string(),
                    mode: DeliveryMode::Enqueue,
                    idempotency_key: None,
                    attribute_sender: false,
                }),
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_full.code, KernelErrorCode::Enospc);

        // Coalesce overflowing MAX_QUEUE_TEXT_BYTES returns ENOSPC.
        let err_coalesce_big = kernel
            .dispatch(
                true,
                &[],
                RpcCall::ProcSend(SendProcMessageRequest {
                    session_id: sess.id,
                    target: None,
                    text: "a".repeat(MAX_QUEUE_TEXT_BYTES),
                    mode: DeliveryMode::Coalesce,
                    idempotency_key: None,
                    attribute_sender: false,
                }),
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_coalesce_big.code, KernelErrorCode::Enospc);

        let list_reply = kernel
            .dispatch(
                false,
                &[ro_grant],
                RpcCall::QueueList {
                    session_id: sess.id,
                    target: None,
                    pending_only: true,
                },
            )
            .await
            .unwrap()
            .reply;
        let items = match list_reply {
            RpcReply::QueueItems(v) => v,
            other => panic!("unexpected reply: {other:?}"),
        };
        assert_eq!(items.len(), MAX_SESSION_QUEUE_ITEMS);

        // Cancel one item -> second cancel returns EBUSY, unknown id returns ENOENT.
        let cancelled = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::QueueCancel {
                    session_id: sess.id,
                    item_id: items[0].id,
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::QueueItem(i) => i,
            other => panic!("unexpected reply: {other:?}"),
        };
        assert_eq!(cancelled.status, QueueItemStatus::Cancelled);

        let err_busy = kernel
            .dispatch(
                true,
                &[],
                RpcCall::QueueCancel {
                    session_id: sess.id,
                    item_id: items[0].id,
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_busy.code, KernelErrorCode::Ebusy);

        let err_missing = kernel
            .dispatch(
                true,
                &[],
                RpcCall::QueueCancel {
                    session_id: sess.id,
                    item_id: QueueItemId([0xfe; 16]),
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err_missing.code, KernelErrorCode::Enoent);

        // Clear remaining 255 items.
        let cleared = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::QueueClear {
                    session_id: sess.id,
                    target: None,
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::ClearedCount(c) => c,
            other => panic!("unexpected reply: {other:?}"),
        };
        assert_eq!(cleared as usize, MAX_SESSION_QUEUE_ITEMS - 1);
    }

    #[tokio::test]
    async fn e2e_pipe_proc_raw_bytes_stdin_close_stderr_eof_events_and_vault_env() {
        use octoii_client::OctoiiClient;
        use octoii_core::{FsScope, MountMode, VerifiedMount};

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("workspace");
        std::fs::create_dir_all(&ws).unwrap();

        let node = LocalNode::open(root.join("node")).unwrap();
        let daemon = crate::Daemon::start_with_clock(node, Clock::fixed(60_000))
            .await
            .unwrap();
        let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

        let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
        let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
        let session = client
            .session_create("pipe-e2e", fs_scope, vec![])
            .await
            .unwrap();

        // Reserved env keys cannot be forged by caller.
        for reserved in ["OCTOII_VAULT_PROXY", "OSC7577_TOKEN", "OSC7901_TOKEN"] {
            let err = client
                .proc_spawn(SpawnProcRequest {
                    session_id: session.id,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "true".into()],
                    cwd: Some(ws.clone()),
                    env: BTreeMap::from([(reserved.to_string(), "forged".to_string())]),
                    size: PtySize::default(),
                    access_mode: AccessMode::Auto,
                    parent: None,
                    parent_exit_policy: ParentExitPolicy::Detached,
                    sandboxed: false,
                    io: ProcIo::Pipe,
                    idempotency_key: None,
                })
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
            ));
        }

        let (_sub, mut ev_rx) = client.events_watch(0, Some(session.id)).await.unwrap();

        let py_script = r#"import json, os, sys
raw_in = sys.stdin.buffer.read()
assert os.environ.get('OCTOII_PROC')
assert os.environ.get('OCTOII_SESSION')
assert os.environ.get('OCTOII_NODE')
assert os.environ.get('OCTOII_SOCK')
assert os.environ.get('OCTOII_VAULT_PROXY')
assert 'OSC7577_TOKEN' not in os.environ
assert 'OSC7901_TOKEN' not in os.environ
sys.stdout.buffer.write(b'OUT:' + raw_in)
sys.stdout.buffer.flush()
sys.stderr.buffer.write(b'ERR:' + json.dumps({'ok': True}).encode('utf-8') + b'\n\x00\xfe')
sys.stderr.buffer.flush()
"#;
        let proc_view = client
            .proc_spawn(SpawnProcRequest {
                session_id: session.id,
                program: "python3".into(),
                args: vec!["-u".into(), "-c".into(), py_script.into()],
                cwd: Some(ws.clone()),
                env: BTreeMap::new(),
                size: PtySize { cols: 0, rows: 0 },
                access_mode: AccessMode::Auto,
                parent: None,
                parent_exit_policy: ParentExitPolicy::Detached,
                sandboxed: false,
                io: ProcIo::Pipe,
                idempotency_key: None,
            })
            .await
            .unwrap();
        assert_eq!(proc_view.io, ProcIo::Pipe);
        let inst = proc_view.instance;

        let part1 = b"{\"jsonrpc\":\"2.0\",\"id\":1}\n";
        let part2: &[u8] = &[0x00, 0x01, b'\n', b'\r', b'\n', 0xfe, 0xff];
        client
            .proc_pipe_write(inst, part1.to_vec(), false)
            .await
            .unwrap();
        client
            .proc_pipe_write(inst, part2.to_vec(), true)
            .await
            .unwrap();

        // Writing after stdin was closed returns EBUSY.
        let closed_err = client
            .proc_pipe_write(inst, b"late".to_vec(), false)
            .await
            .unwrap_err();
        assert!(matches!(
            closed_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Ebusy
        ));

        let mut got_stdout = Vec::new();
        let mut got_stderr = Vec::new();
        let mut saw_eof = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let chunk = client.proc_pipe_read(inst, 65_536, Some(1_000)).await.unwrap();
            got_stdout.extend_from_slice(&chunk.stdout);
            got_stderr.extend_from_slice(&chunk.stderr);
            if chunk.eof {
                saw_eof = true;
                break;
            }
        }
        assert!(saw_eof, "expected eof=true from proc_pipe_read");

        let mut expected_stdout = b"OUT:".to_vec();
        expected_stdout.extend_from_slice(part1);
        expected_stdout.extend_from_slice(part2);
        assert_eq!(
            got_stdout, expected_stdout,
            "Pipe stdout must preserve LF and binary bytes verbatim without PTY CRLF translation"
        );
        assert_eq!(got_stderr, b"ERR:{\"ok\": true}\n\x00\xfe");

        let waited = client.proc_wait(None, vec![inst], Some(5_000)).await.unwrap();
        assert_eq!(waited.io, ProcIo::Pipe);
        assert!(matches!(
            waited.state,
            ProcStateView::Exited {
                code: Some(0),
                reason: ExitReason::Code(0),
            }
        ));

        let mut saw_exited_event = false;
        let ev_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < ev_deadline {
            let rem = ev_deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(rem, ev_rx.recv()).await {
                Ok(Some(ev)) => {
                    if matches!(
                        ev.kind,
                        KernelEventKind::ProcExited {
                            instance,
                            code: Some(0),
                            reason: ExitReason::Code(0),
                            ..
                        } if instance == inst
                    ) {
                        saw_exited_event = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(saw_exited_event, "expected KernelEventKind::ProcExited");

        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn e2e_pipe_proc_rejects_pty_ops_supports_pause_interrupt_kill_and_cascade_stop() {
        use octoii_client::OctoiiClient;
        use octoii_core::{FsScope, MountMode, VerifiedMount};

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("workspace");
        std::fs::create_dir_all(&ws).unwrap();

        let node = LocalNode::open(root.join("node")).unwrap();
        let daemon = crate::Daemon::start_with_clock(node, Clock::fixed(70_000))
            .await
            .unwrap();
        let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

        let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
        let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
        let session = client
            .session_create("pipe-lifecycle", fs_scope, vec![])
            .await
            .unwrap();

        // Spawn long-lived parent Pipe proc and a CascadeStop child Pipe proc trapping SIGINT.
        let parent = client
            .proc_spawn(SpawnProcRequest {
                session_id: session.id,
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "exec sleep 30".into()],
                cwd: Some(ws.clone()),
                env: BTreeMap::new(),
                size: PtySize::default(),
                access_mode: AccessMode::Auto,
                parent: None,
                parent_exit_policy: ParentExitPolicy::Detached,
                sandboxed: false,
                io: ProcIo::Pipe,
                idempotency_key: None,
            })
            .await
            .unwrap();

        let trap_script = r#"import signal, sys, time
def on_int(signum, frame):
    sys.stdout.buffer.write(b"GOT_INT\n")
    sys.stdout.buffer.flush()
signal.signal(signal.SIGINT, on_int)
sys.stdout.buffer.write(b"READY\n")
sys.stdout.buffer.flush()
while True:
    time.sleep(0.05)
"#;
        let child = client
            .proc_spawn(SpawnProcRequest {
                session_id: session.id,
                program: "python3".into(),
                args: vec!["-u".into(), "-c".into(), trap_script.into()],
                cwd: Some(ws.clone()),
                env: BTreeMap::new(),
                size: PtySize::default(),
                access_mode: AccessMode::Auto,
                parent: Some(parent.instance),
                parent_exit_policy: ParentExitPolicy::CascadeStop,
                sandboxed: false,
                io: ProcIo::Pipe,
                idempotency_key: None,
            })
            .await
            .unwrap();

        // PTY-only RPCs MUST return EPERM on Pipe procs.
        let attach_err = client
            .terminal_attach(child.instance, TerminalRole::Observer, None)
            .await
            .unwrap_err();
        assert!(matches!(
            attach_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));
        let read_err = client.proc_read(child.instance, 10).await.unwrap_err();
        assert!(matches!(
            read_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));
        let grep_err = client
            .proc_grep(child.instance, GrepQuery::literal("READY"))
            .await
            .unwrap_err();
        assert!(matches!(
            grep_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));
        let hist_err = client
            .terminal_history(child.instance, u64::MAX, 10)
            .await
            .unwrap_err();
        assert!(matches!(
            hist_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));
        let detach_err = client
            .terminal_detach(child.instance, TerminalAttachmentId(999))
            .await
            .unwrap_err();
        assert!(matches!(
            detach_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));
        let input_err = client
            .terminal_input(child.instance, TerminalAttachmentId(999), vec![])
            .await
            .unwrap_err();
        assert!(matches!(
            input_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));

        // Wait until child signals READY.
        let mut buf = Vec::new();
        let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !buf.windows(6).any(|w| w == b"READY\n") {
            assert!(tokio::time::Instant::now() < ready_deadline);
            let chunk = client
                .proc_pipe_read(child.instance, 1024, Some(1_000))
                .await
                .unwrap();
            buf.extend_from_slice(&chunk.stdout);
        }

        // Pause & Resume work on Pipe proc.
        client.proc_pause(child.instance).await.unwrap();
        let paused_list = client.proc_list(Some(session.id)).await.unwrap();
        assert!(
            paused_list
                .iter()
                .any(|p| p.instance == child.instance && p.state == ProcStateView::Paused)
        );
        client.proc_resume(child.instance).await.unwrap();

        // Interrupt delivers SIGINT without killing the trapping Pipe proc.
        let signaled = client
            .proc_stop(child.instance, StopSignal::Interrupt, false)
            .await
            .unwrap();
        assert_eq!(signaled, vec![child.instance]);

        let mut int_buf = Vec::new();
        let int_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !int_buf.windows(8).any(|w| w == b"GOT_INT\n") {
            assert!(tokio::time::Instant::now() < int_deadline);
            let chunk = client
                .proc_pipe_read(child.instance, 1024, Some(1_000))
                .await
                .unwrap();
            assert!(!chunk.eof);
            int_buf.extend_from_slice(&chunk.stdout);
        }
        let running_list = client.proc_list(Some(session.id)).await.unwrap();
        assert!(
            running_list
                .iter()
                .any(|p| p.instance == child.instance && p.state == ProcStateView::Running)
        );

        // Stopping parent with Kill (cascade=false) MUST trigger CascadeStop on child!
        let stopped_parent = client
            .proc_stop(parent.instance, StopSignal::Kill, false)
            .await
            .unwrap();
        assert_eq!(stopped_parent, vec![parent.instance]);

        let child_exited = client
            .proc_wait(None, vec![child.instance], Some(5_000))
            .await
            .unwrap();
        assert!(matches!(
            child_exited.state,
            ProcStateView::Exited {
                reason: ExitReason::StoppedByCaller,
                ..
            }
        ));

        // Interrupting an already-exited Pipe proc returns EBUSY.
        let int_exited_err = client
            .proc_stop(child.instance, StopSignal::Interrupt, false)
            .await
            .unwrap_err();
        assert!(matches!(
            int_exited_err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Ebusy
        ));

        daemon.shutdown().await;
    }
}
