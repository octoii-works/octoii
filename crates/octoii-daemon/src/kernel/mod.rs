//! Octoii microkernel state machine and `octoii/v1` RPC dispatcher.
//!
//! Decomposed strictly along RFC-0002 object and cross-cutting boundaries:
//! - [`session`]  — `Session` lifecycle, CAS layout, `fs.read`, archive/delete GC
//! - [`proc`]     — `Proc` (`Pty | Pipe`) spawn, two-phase `OCTOII_TOKEN`, `secret_refs`, stop/pause/read/grep/wait
//! - [`pump`]     — always-on headless per-PTY output pump (4-bucket OSC, Bucket A, redaction, EventBus)
//! - [`terminal`] — `proc.attach/detach/input` (`expected_prompt_id`), `SizeOwner`, history paging
//! - [`queue`]    — durable delivery queue (`proc.send`, `queue.*`) + background drainer
//! - [`artifact`] — BLAKE3 content-addressed binary blobs with quotas and read-back verification
//! - [`ask`]      — human-in-the-loop `ask.request / reply / list`

mod artifact;
mod ask;
mod proc;
mod pump;
mod queue;
mod session;
mod terminal;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use octoii_core::{
    ActorId, ArtifactMeta, AskId, AskRecord, Caps, EventSubId, ExitReason, GrantClaims, GrantId,
    KernelError, KernelEventKind, NodeId, PressureAction, PressureLevel, ProcInstance,
    ProcResourceUsage, QueueItem, Session, SessionId, SignedGrant, StopSignal,
    TerminalAttachmentId, TerminalRole,
};
use octoii_protocol::{
    EventSubscription, NodeInfo, NodeMetrics, ProcStateView, ProcView, RpcCall, RpcReply,
    TerminalStreamEvent,
};
use octoii_runtime::{Clock, LocalNode};
use octoii_term::{TermHandle, TerminalAttachment as PtyAttachment};
use octoii_vault_proxy::policy::SecretBinding;
use tokio::sync::{Mutex as AsyncMutex, broadcast, watch};
use zeroize::Zeroizing;

use crate::pipe::PipeHandle;
use crate::pty::PtyManager;
use crate::runtime::pressure::{self, HostPressureSnapshot};
use crate::runtime::{KernelRuntime, ProcPrincipal, SubscribedEventStream};
use crate::store::KernelPersistence;

pub(super) const MAX_IDEMPOTENCY_ENTRIES: usize = 2048;

/// Authenticated caller identity, session scope, and optional delegated grant / proc token claims.
pub(super) struct CallerIdentity {
    pub(super) actor: ActorId,
    pub(super) caps: Caps,
    pub(super) allowed_sessions: Option<BTreeSet<SessionId>>,
    pub(super) grant_claims: Option<GrantClaims>,
    pub(super) proc_principal: Option<ProcPrincipal>,
}

/// Result of dispatching one `RpcCall`; streaming calls also attach a PTY or event stream.
pub struct DispatchOutcome {
    pub reply: RpcReply,
    pub stream: Option<AttachedStream>,
    pub events: Option<SubscribedEventStream>,
}

impl DispatchOutcome {
    pub(super) fn ok(reply: RpcReply) -> Self {
        Self {
            reply,
            stream: None,
            events: None,
        }
    }
}

/// Live PTY attachment handed to the connection transport for streaming.
///
/// Consumes the already-filtered, redacted, batched, and deduplicated per-PTY broadcast stream
/// produced by the daemon's always-on headless PTY pump (single source of truth).
pub struct AttachedStream {
    pub target: ProcInstance,
    pub attachment_id: TerminalAttachmentId,
    pub handle: TermHandle,
    pub stream_rx: broadcast::Receiver<TerminalStreamEvent>,
    pub(crate) _pty_attachment: PtyAttachment,
}

#[derive(Clone)]
pub(super) enum ProcBackend {
    Pty(TermHandle),
    Pipe(Arc<PipeHandle>),
}

pub(super) struct LiveProc {
    pub(super) view: ProcView,
    pub(super) backend: ProcBackend,
    pub(super) stream_tx: Option<broadcast::Sender<TerminalStreamEvent>>,
    pub(super) pending_exit_reason: Option<ExitReason>,
}

#[derive(Clone)]
pub(super) struct AttachmentRecord {
    pub(super) target: ProcInstance,
    pub(super) role: TerminalRole,
    pub(super) attachment_gen: u64,
    pub(super) owner_epoch: Option<u64>,
}

pub(super) struct KernelStore {
    pub(super) sessions: BTreeMap<SessionId, Session>,
    pub(super) procs: BTreeMap<ProcInstance, LiveProc>,
    pub(super) attachments: BTreeMap<TerminalAttachmentId, AttachmentRecord>,
    pub(super) asks: BTreeMap<AskId, AskRecord>,
    pub(super) ask_open_idem: BTreeMap<String, AskId>,
    pub(super) ask_reply_idem: BTreeMap<String, AskRecord>,
    pub(super) artifacts: BTreeMap<(SessionId, String), ArtifactMeta>,
    pub(super) artifact_put_idem: BTreeMap<String, ArtifactMeta>,
    pub(super) queue: Vec<QueueItem>,
    pub(super) send_idem: BTreeMap<String, QueueItem>,
    pub(super) spawn_idem: BTreeMap<String, ProcView>,
    pub(super) grant_spawn_counts: BTreeMap<GrantId, u32>,
    pub(super) draining_procs: BTreeSet<ProcInstance>,
    pub(super) event_subs: BTreeMap<EventSubId, watch::Sender<bool>>,
}

/// Shared microkernel instance.
#[derive(Clone)]
pub struct Microkernel {
    pub(super) node: LocalNode,
    pub(super) clock: Clock,
    pub(super) started_ms: u64,
    pub(super) vault_proxy_addr: Arc<StdMutex<Option<String>>>,
    pub(super) runtime: KernelRuntime,
    pub(super) persistence: KernelPersistence,
    pub(super) pty: Arc<AsyncMutex<PtyManager>>,
    pub(super) store: Arc<StdMutex<KernelStore>>,
    pub(super) next_attachment_id: Arc<AtomicU64>,
    pub(super) next_event_sub_id: Arc<AtomicU64>,
    pub(super) proc_events: broadcast::Sender<ProcView>,
    pub(super) non_critical_writes_paused: Arc<AtomicBool>,
    pub(super) last_pressure: Arc<StdMutex<HostPressureSnapshot>>,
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
        let runtime = KernelRuntime::with_event_log(node.storage_dir().join("events.o1.log"))?;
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
            non_critical_writes_paused: Arc::new(AtomicBool::new(false)),
            last_pressure: Arc::new(StdMutex::new(HostPressureSnapshot::default())),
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

    pub fn unwatch_events(&self, sub_id: EventSubId) {
        if let Ok(mut guard) = self.store.lock()
            && let Some(cancel_tx) = guard.event_subs.remove(&sub_id)
        {
            let _ = cancel_tx.send(true);
        }
    }

    pub fn non_critical_writes_paused(&self) -> bool {
        self.non_critical_writes_paused.load(Ordering::Acquire)
    }

    /// Evaluates one host resource pressure snapshot (RFC-0002 §1.1):
    /// - Publishes `KernelEventKind::NodePressure` on state change or sustained non-Normal pressure.
    /// - Applies deterministic defense (`PauseNonCriticalWrites`, `Freeze`, or `Kill` of unfocused
    ///   background procs only — never auto-kills a controller-focused interactive terminal).
    pub async fn enforce_pressure_snapshot(
        &self,
        snapshot: HostPressureSnapshot,
        notify_only: bool,
    ) -> PressureAction {
        let changed = self
            .last_pressure
            .lock()
            .map(|mut prev| {
                let diff = *prev != snapshot;
                *prev = snapshot;
                diff
            })
            .unwrap_or(true);

        let (worst_level, worst_resource) = snapshot.worst();
        if changed || worst_level != PressureLevel::Normal {
            self.runtime.events().publish(
                self.clock.now_ms(),
                self.node.root_actor(),
                None,
                KernelEventKind::NodePressure {
                    memory: snapshot.memory,
                    cpu_io: snapshot.cpu_io,
                    disk: snapshot.disk,
                },
            );
        }

        let (usage, instances): (Vec<ProcResourceUsage>, BTreeMap<octoii_core::ProcId, ProcInstance>) = {
            let Ok(guard) = self.store.lock() else {
                return PressureAction::None;
            };
            let focused_targets: BTreeSet<ProcInstance> = guard
                .attachments
                .values()
                .filter(|att| att.role == TerminalRole::Controller)
                .map(|att| att.target)
                .collect();
            let mut usage = Vec::new();
            let mut instances = BTreeMap::new();
            for (&inst, live) in &guard.procs {
                if live.view.state.is_terminal() {
                    continue;
                }
                let rss_bytes = live
                    .view
                    .pid
                    .map(pressure::probe_proc_rss_bytes)
                    .unwrap_or(0);
                usage.push(ProcResourceUsage {
                    proc_id: inst.proc_id,
                    rss_bytes,
                    cpu_permille: 0,
                    focused: focused_targets.contains(&inst),
                    paused: matches!(live.view.state, ProcStateView::Paused),
                });
                instances.insert(inst.proc_id, inst);
            }
            (usage, instances)
        };

        let action = self
            .runtime
            .evaluate_pressure(worst_level, worst_resource, notify_only, &usage);

        match action {
            PressureAction::None => {
                self.non_critical_writes_paused
                    .store(false, Ordering::Release);
            }
            PressureAction::PauseNonCriticalWrites => {
                self.non_critical_writes_paused
                    .store(true, Ordering::Release);
            }
            PressureAction::NotifyAndBackoff => {}
            PressureAction::Freeze(proc_id) => {
                if let Some(&inst) = instances.get(&proc_id) {
                    let _ = self.pause_or_resume_proc(inst, true, self.node.root_actor());
                }
            }
            PressureAction::Kill(proc_id) => {
                if let Some(&inst) = instances.get(&proc_id) {
                    let _ = self
                        .stop_proc_with_reason(
                            inst,
                            StopSignal::Terminate,
                            true,
                            ExitReason::HostPressureKilled,
                        )
                        .await;
                }
            }
        }
        action
    }

    /// Authorizes an incoming call across the 3 RFC-0002 §2.1 principals:
    /// 1. Local spawned `Proc` presenting two-phase `OCTOII_TOKEN` over verified local UDS;
    /// 2. Local root owner over UDS with empty `grant_chain` and no `proc_token`;
    /// 3. Remote or delegated `Actor` presenting a valid Ed25519 `SignedGrant` chain.
    pub(super) fn authorize(
        &self,
        is_local_root: bool,
        grant_chain: &[SignedGrant],
        proc_token: Option<&str>,
        required_caps: Caps,
        session: Option<SessionId>,
    ) -> Result<CallerIdentity, KernelError> {
        if let Some(tok) = proc_token {
            if !is_local_root {
                return Err(KernelError::eperm(
                    "proc_token authentication is restricted to local UDS",
                ));
            }
            let principal = self
                .runtime
                .proc_tokens()
                .authenticate(tok, required_caps, session)?;
            let allowed_sessions = if principal.caps.contains(Caps::CROSS_SESSION) {
                None
            } else {
                Some([principal.session_id].into_iter().collect())
            };
            return Ok(CallerIdentity {
                actor: principal.owner_actor,
                caps: principal.caps,
                allowed_sessions,
                grant_claims: None,
                proc_principal: Some(principal),
            });
        }
        if is_local_root && grant_chain.is_empty() {
            return Ok(CallerIdentity {
                actor: self.node.root_actor(),
                caps: Caps::OWNER_FULL,
                allowed_sessions: None,
                grant_claims: None,
                proc_principal: None,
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
            caps: claims.caps,
            allowed_sessions: claims.scope.sessions.clone(),
            grant_claims: Some(claims),
            proc_principal: None,
        })
    }

    /// Dispatches a single `octoii/v1` RPC call without a child `proc_token`.
    pub async fn dispatch(
        &self,
        is_local_root: bool,
        grant_chain: &[SignedGrant],
        call: RpcCall,
    ) -> Result<DispatchOutcome, KernelError> {
        self.dispatch_with_token(is_local_root, grant_chain, None, call)
            .await
    }

    /// Dispatches a single `octoii/v1` RPC call with optional local child `proc_token`.
    pub async fn dispatch_with_token(
        &self,
        is_local_root: bool,
        grant_chain: &[SignedGrant],
        proc_token: Option<&str>,
        call: RpcCall,
    ) -> Result<DispatchOutcome, KernelError> {
        match call {
            // --- Node ---
            RpcCall::NodeInfo => {
                self.authorize(is_local_root, grant_chain, proc_token, Caps::READ, None)?;
                Ok(DispatchOutcome::ok(RpcReply::NodeInfo(NodeInfo {
                    node_id: self.node.node_id(),
                    name: self.node.name().to_string(),
                    os: std::env::consts::OS.to_string(),
                    arch: std::env::consts::ARCH.to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    vault_proxy_addr: self.vault_proxy_addr(),
                })))
            }
            RpcCall::NodeMetrics => {
                self.authorize(is_local_root, grant_chain, proc_token, Caps::READ, None)?;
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
                let snap = pressure::sample_host_pressure(self.node.root());
                Ok(DispatchOutcome::ok(RpcReply::NodeMetrics(NodeMetrics {
                    uptime_ms: self.clock.now_ms().saturating_sub(self.started_ms),
                    active_local_procs,
                    disk_available_percent: snap.disk_available_percent,
                    disk_pressure: snap.disk,
                    memory_pressure: snap.memory,
                    cpu_io_pressure: snap.cpu_io,
                })))
            }

            // --- Session ---
            RpcCall::SessionCreate {
                title,
                fs_scope,
                tags,
            } => {
                let caller =
                    self.authorize(is_local_root, grant_chain, proc_token, Caps::SPAWN, None)?;
                let session = self.create_session(title, fs_scope, tags, caller.actor)?;
                Ok(DispatchOutcome::ok(RpcReply::Session(session)))
            }
            RpcCall::SessionList => {
                let caller =
                    self.authorize(is_local_root, grant_chain, proc_token, Caps::READ, None)?;
                Ok(DispatchOutcome::ok(RpcReply::Sessions(
                    self.list_sessions(caller.allowed_sessions.as_ref())?,
                )))
            }
            RpcCall::SessionGet { session_id } => {
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                Ok(DispatchOutcome::ok(RpcReply::Session(
                    self.get_session(session_id)?,
                )))
            }
            RpcCall::SessionUpdateState {
                session_id,
                expected_rev,
                status,
            } => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::ADMIN,
                    Some(session_id),
                )?;
                let updated = self
                    .update_session_state(session_id, expected_rev, status, caller.actor)
                    .await?;
                Ok(DispatchOutcome::ok(RpcReply::Session(updated)))
            }
            RpcCall::SessionUpdateLayout {
                session_id,
                expected_rev,
                layout,
            } => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
                let updated =
                    self.update_session_layout(session_id, expected_rev, layout, caller.actor)?;
                Ok(DispatchOutcome::ok(RpcReply::Session(updated)))
            }
            RpcCall::SessionFsRead {
                session_id,
                path,
                start_line,
                max_lines,
            } => {
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let slice = self
                    .fs_read_session(session_id, path, start_line, max_lines)
                    .await?;
                Ok(DispatchOutcome::ok(RpcReply::FileSlice(slice)))
            }

            // --- Proc ---
            RpcCall::ProcSpawn(req) => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SPAWN,
                    Some(req.session_id),
                )?;
                let view = self.spawn_proc(req, caller).await?;
                Ok(DispatchOutcome::ok(RpcReply::Proc(view)))
            }
            RpcCall::ProcList { session_id } => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    session_id,
                )?;
                Ok(DispatchOutcome::ok(RpcReply::Procs(
                    self.list_procs(session_id, caller.allowed_sessions.as_ref())?,
                )))
            }
            RpcCall::ProcGet { target } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                Ok(DispatchOutcome::ok(RpcReply::Proc(self.get_proc(target)?)))
            }
            RpcCall::ProcStop {
                target,
                signal,
                cascade,
            } => {
                let session_id = self.proc_session(target)?;
                let required_caps = match signal {
                    octoii_core::StopSignal::Interrupt => Caps::SEND,
                    octoii_core::StopSignal::Terminate | octoii_core::StopSignal::Kill => {
                        Caps::ADMIN
                    }
                };
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    required_caps,
                    Some(session_id),
                )?;
                let stopped = self.stop_proc(target, signal, cascade).await?;
                Ok(DispatchOutcome::ok(RpcReply::Stopped(stopped)))
            }
            RpcCall::ProcRead {
                target,
                history_lines,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let snapshot = self.read_proc(target, history_lines).await?;
                Ok(DispatchOutcome::ok(RpcReply::ProcSnapshot(snapshot)))
            }
            RpcCall::ProcGrep { target, query } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let matches = self.grep_proc(target, query).await?;
                Ok(DispatchOutcome::ok(RpcReply::GrepMatches(matches)))
            }
            RpcCall::ProcPause { target } => {
                let session_id = self.proc_session(target)?;
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
                self.pause_or_resume_proc(target, true, caller.actor)?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::ProcResume { target } => {
                let session_id = self.proc_session(target)?;
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
                self.pause_or_resume_proc(target, false, caller.actor)?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::ProcWait {
                waiter,
                targets,
                timeout_ms,
            } => {
                self.authorize(is_local_root, grant_chain, proc_token, Caps::READ, None)?;
                let view = self.wait_procs(waiter, targets, timeout_ms).await?;
                Ok(DispatchOutcome::ok(RpcReply::Proc(view)))
            }
            RpcCall::ProcPipeWrite {
                target,
                bytes,
                close_stdin,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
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
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let (handle, _) = self.proc_pipe_handle(target)?;
                let chunk = handle
                    .read_chunk(usize::try_from(max_bytes).unwrap_or(usize::MAX), timeout_ms)
                    .await;
                Ok(DispatchOutcome::ok(RpcReply::PipeChunk(chunk)))
            }

            // --- Terminal ---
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
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    caps,
                    Some(session_id),
                )?;
                self.attach_terminal(target, role, initial_size).await
            }
            RpcCall::TerminalDetach {
                target,
                attachment_id,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                self.detach_terminal(target, attachment_id).await?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::TerminalInput {
                target,
                attachment_id,
                keys,
                expected_prompt_id,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
                self.handle_terminal_input(target, attachment_id, keys, expected_prompt_id)
                    .await?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::TerminalClaimSize {
                target,
                attachment_id,
                mode,
                size,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let snapshot = self
                    .claim_terminal_size(target, attachment_id, mode, size)
                    .await?;
                Ok(DispatchOutcome::ok(RpcReply::SizeOwner(snapshot)))
            }
            RpcCall::TerminalReleaseSize {
                target,
                attachment_id,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let snapshot = self.release_terminal_size(target, attachment_id).await?;
                Ok(DispatchOutcome::ok(RpcReply::SizeOwner(snapshot)))
            }
            RpcCall::TerminalHistory {
                target,
                before_line,
                max_lines,
            } => {
                let session_id = self.proc_session(target)?;
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let history = self.fetch_terminal_history(target, before_line, max_lines)?;
                Ok(DispatchOutcome::ok(RpcReply::History(history)))
            }

            // --- Grant & Vault ---
            RpcCall::GrantRevoke { grant_id } => {
                self.authorize(is_local_root, grant_chain, proc_token, Caps::ADMIN, None)?;
                self.runtime.revoke_grant(grant_id);
                let (grants, actors) = self.runtime.snapshot_revocations();
                self.persistence.save_revocations(&grants, &actors).map_err(|e| {
                    KernelError::einternal(format!("persist revocations failed: {e}"))
                })?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::ActorRevoke { actor } => {
                self.authorize(is_local_root, grant_chain, proc_token, Caps::ADMIN, None)?;
                self.runtime.revoke_actor(actor);
                let (grants, actors) = self.runtime.snapshot_revocations();
                self.persistence.save_revocations(&grants, &actors).map_err(|e| {
                    KernelError::einternal(format!("persist revocations failed: {e}"))
                })?;
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::VaultBindSecret {
                caller_token,
                secret_ref,
                allowed_hosts,
                header_name,
                header_prefix,
                secret_value,
            } => {
                self.authorize(is_local_root, grant_chain, proc_token, Caps::ADMIN, None)?;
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
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }
            RpcCall::VaultRevokeCaller { caller_token } => {
                self.authorize(is_local_root, grant_chain, proc_token, Caps::ADMIN, None)?;
                self.runtime.secret_vault().revoke_caller(&caller_token);
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }

            // --- Events ---
            RpcCall::EventsWatch {
                after_seq,
                session_id,
            } => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    session_id,
                )?;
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
                self.authorize(is_local_root, grant_chain, proc_token, Caps::READ, None)?;
                self.unwatch_events(sub_id);
                Ok(DispatchOutcome::ok(RpcReply::Ack))
            }

            // --- Ask ---
            RpcCall::AskRequest(req) => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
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
                let session_id = self.ask_session(id)?;
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::APPROVE,
                    Some(session_id),
                )?;
                let record = self.reply_ask(id, caller.actor, digest, answer, idempotency_key)?;
                Ok(DispatchOutcome::ok(RpcReply::Ask(record)))
            }
            RpcCall::AskList {
                session_id,
                pending_only,
            } => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    session_id,
                )?;
                let asks =
                    self.list_asks(session_id, pending_only, caller.allowed_sessions.as_ref())?;
                Ok(DispatchOutcome::ok(RpcReply::Asks(asks)))
            }

            // --- Artifacts ---
            RpcCall::ArtifactPut {
                session_id,
                mime,
                name,
                bytes,
                idempotency_key,
            } => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
                let meta = self.put_artifact(
                    session_id,
                    caller.actor,
                    mime,
                    name,
                    bytes,
                    idempotency_key,
                )?;
                Ok(DispatchOutcome::ok(RpcReply::ArtifactMeta(meta)))
            }
            RpcCall::ArtifactGet {
                session_id,
                hash_hex,
            } => {
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let blob = self.get_artifact(session_id, &hash_hex).await?;
                Ok(DispatchOutcome::ok(RpcReply::ArtifactBlob(blob)))
            }
            RpcCall::ArtifactStat {
                session_id,
                hash_hex,
            } => {
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let meta = self.stat_artifact(session_id, &hash_hex)?;
                Ok(DispatchOutcome::ok(RpcReply::ArtifactMeta(meta)))
            }
            RpcCall::ArtifactList { session_id } => {
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let artifacts = self.list_artifacts(session_id)?;
                Ok(DispatchOutcome::ok(RpcReply::Artifacts(artifacts)))
            }

            // --- Delivery Queue ---
            RpcCall::ProcSend(req) => {
                let caller = self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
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
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::READ,
                    Some(session_id),
                )?;
                let items = self.list_queue(session_id, target, pending_only)?;
                Ok(DispatchOutcome::ok(RpcReply::QueueItems(items)))
            }
            RpcCall::QueueCancel {
                session_id,
                item_id,
            } => {
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
                let item = self.cancel_queue_item(session_id, item_id)?;
                Ok(DispatchOutcome::ok(RpcReply::QueueItem(item)))
            }
            RpcCall::QueueClear { session_id, target } => {
                self.authorize(
                    is_local_root,
                    grant_chain,
                    proc_token,
                    Caps::SEND,
                    Some(session_id),
                )?;
                let cleared = self.clear_queue(session_id, target)?;
                Ok(DispatchOutcome::ok(RpcReply::ClearedCount(cleared)))
            }
        }
    }

    pub(super) fn proc_session(&self, target: ProcInstance) -> Result<SessionId, KernelError> {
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

    pub(super) fn proc_pty_handle(&self, target: ProcInstance) -> Result<TermHandle, KernelError> {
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

    pub(super) fn proc_pipe_handle(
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

    pub(super) fn require_attachment(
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
}

pub(super) fn record_idem<T>(map: &mut BTreeMap<String, T>, key: String, value: T) {
    if map.len() >= MAX_IDEMPOTENCY_ENTRIES {
        map.clear();
    }
    map.insert(key, value);
}
