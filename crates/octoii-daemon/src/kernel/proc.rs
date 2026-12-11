//! Process lifecycle (`proc.spawn / list / get / stop / pause / resume / wait / read / grep`),
//! two-phase `OCTOII_TOKEN` issuance/revocation, and spawn-boundary `secret_refs` injection.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use octoii_core::{
    AccessMode, ActorId, BlockedKind, Caps, ExitReason, GrepMatch, GrepQuery, KernelError,
    KernelEventKind, MountMode, NetScope, ParentExitPolicy, ProcActivity, ProcId, ProcInstance,
    ProcIo, ProcReadSnapshot, SessionId, SessionStatus, StopSignal,
};
use octoii_protocol::{ProcStateView, ProcView, SpawnProcRequest, TerminalStreamEvent};
use octoii_sandbox::{SandboxNetPolicy, ScopedMount, ScopedPolicy};
use octoii_term::{
    ControlPrincipal, TermHandle, TerminalAttachment as PtyAttachment, ViewerId, ViewerRole,
};
use tokio::sync::{broadcast, watch};
use zeroize::Zeroizing;

use crate::pipe::PipeHandle;
use crate::pty::build_spawn_spec;
use crate::runtime::{PtyPipeline, process_control};

use super::{CallerIdentity, LiveProc, Microkernel, ProcBackend, record_idem};

const MAX_READ_HISTORY_LINES: u16 = 2000;
const MAX_GREP_SCAN_LINES: usize = 20_000;
const GREP_PAGE_SIZE: usize = 256;

impl Microkernel {
    pub(super) fn list_procs(
        &self,
        session_id: Option<SessionId>,
        allowed_sessions: Option<&BTreeSet<SessionId>>,
    ) -> Result<Vec<ProcView>, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        Ok(guard
            .procs
            .values()
            .filter(|p| {
                session_id.is_none_or(|sid| p.view.session_id == sid)
                    && allowed_sessions
                        .is_none_or(|allowed| allowed.contains(&p.view.session_id))
            })
            .map(|p| p.view.clone())
            .collect())
    }

    pub(super) fn get_proc(&self, target: ProcInstance) -> Result<ProcView, KernelError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| KernelError::einternal("store lock poisoned"))?;
        guard
            .procs
            .get(&target)
            .map(|p| p.view.clone())
            .ok_or_else(|| KernelError::enoent(format!("proc {} not found", target.proc_id)))
    }

    pub(super) async fn spawn_proc(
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

        // Compute effective NetScope (fail-closed `None` by default when sandboxed) and enforce
        // monotonic attenuation against both parent Proc and delegated Grant ceilings.
        let effective_net = req.net_scope.unwrap_or(if req.sandboxed {
            NetScope::None
        } else {
            NetScope::Full
        });
        if let Some(proc_principal) = &caller.proc_principal {
            if req.access_mode > proc_principal.access_mode {
                return Err(KernelError::eperm(format!(
                    "requested access_mode {:?} exceeds parent proc ceiling {:?}",
                    req.access_mode, proc_principal.access_mode
                )));
            }
            if effective_net > proc_principal.net_scope {
                return Err(KernelError::eperm(format!(
                    "requested net_scope {:?} exceeds parent proc ceiling {:?}",
                    effective_net, proc_principal.net_scope
                )));
            }
        }
        if let Some(claims) = &caller.grant_claims
            && effective_net > claims.scope.net_scope
        {
            return Err(KernelError::eperm(format!(
                "requested net_scope {:?} exceeds grant ceiling {:?}",
                effective_net, claims.scope.net_scope
            )));
        }

        // Resolve and authorize any spawn-boundary `secret_refs` (RFC-0002 §1.1).
        let mut injected_secrets: Vec<(String, Zeroizing<String>)> = Vec::new();
        if !req.secret_refs.is_empty() {
            if !caller.caps.contains(Caps::VAULT) {
                return Err(KernelError::eperm(
                    "secret_refs injection requires Caps::VAULT",
                ));
            }
            for secret_ref in &req.secret_refs {
                if let Some(claims) = &caller.grant_claims
                    && !claims.scope.allowed_secrets.contains(secret_ref)
                {
                    return Err(KernelError::eperm(format!(
                        "secret_ref '{secret_ref}' is not in grant allowed_secrets"
                    )));
                }
                if let Some(pp) = &caller.proc_principal
                    && !pp.allowed_secrets.contains(secret_ref)
                {
                    return Err(KernelError::eperm(format!(
                        "secret_ref '{secret_ref}' is not in parent proc allowed_secrets"
                    )));
                }
                let val = self
                    .runtime
                    .secret_vault()
                    .lookup_secret_value(secret_ref)
                    .ok_or_else(|| {
                        KernelError::enoent(format!("vault secret_ref '{secret_ref}' not found"))
                    })?;
                let env_key = secret_ref_to_env_name(secret_ref)?;
                injected_secrets.push((env_key, val));
            }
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

        // Issue two-phase `OCTOII_TOKEN` (Pending -> Active on first UDS call -> Revoked on exit).
        let allowed_secrets: BTreeSet<String> = if let Some(claims) = &caller.grant_claims {
            claims.scope.allowed_secrets.clone()
        } else if let Some(pp) = &caller.proc_principal {
            pp.allowed_secrets.clone()
        } else {
            req.secret_refs.iter().cloned().collect()
        };
        let proc_token = self.runtime.proc_tokens().issue(
            instance,
            req.session_id,
            actor,
            caller.caps,
            req.access_mode,
            effective_net,
            allowed_secrets,
        );

        let vault_proxy_addr = self.vault_proxy_addr();
        let mut kernel_env: Vec<(String, String)> = vec![
            ("OCTOII_PROC".to_string(), instance.proc_id.to_string()),
            ("OCTOII_SESSION".to_string(), req.session_id.to_string()),
            ("OCTOII_NODE".to_string(), self.node.node_id().to_string()),
            (
                "OCTOII_SOCK".to_string(),
                self.node.socket_path().to_string_lossy().into_owned(),
            ),
            ("OCTOII_TOKEN".to_string(), proc_token.as_str().to_string()),
        ];
        if let Some(proxy_addr) = &vault_proxy_addr {
            kernel_env.push(("OCTOII_VAULT_PROXY".to_string(), proxy_addr.clone()));
            if effective_net == NetScope::ProxyOnly {
                kernel_env.push(("NO_PROXY".to_string(), "127.0.0.1,localhost".to_string()));
                kernel_env.push(("no_proxy".to_string(), "127.0.0.1,localhost".to_string()));
            }
        }

        // Build OS-level multi-mount + NetScope sandbox policy when `sandboxed == true`.
        let sandbox_policy: Option<ScopedPolicy> = if req.sandboxed {
            let effective_fs = match caller
                .grant_claims
                .as_ref()
                .and_then(|c| c.scope.fs_scope.as_ref())
            {
                Some(grant_fs) if !grant_fs.mounts.is_empty() => {
                    session.fs_scope.attenuate(grant_fs, req.access_mode)?
                }
                _ => session.fs_scope.clamp_access_mode(req.access_mode),
            };
            let mounts: Vec<ScopedMount> = if effective_fs.mounts.is_empty() {
                vec![ScopedMount {
                    path: cwd.clone(),
                    writable: req.access_mode != AccessMode::ReadOnly,
                }]
            } else {
                effective_fs
                    .mounts
                    .iter()
                    .map(|m| ScopedMount {
                        path: m.path.clone(),
                        writable: m.mode == MountMode::ReadWrite,
                    })
                    .collect()
            };
            let net = match effective_net {
                NetScope::None => SandboxNetPolicy::None,
                NetScope::ProxyOnly => SandboxNetPolicy::ProxyOnly {
                    loopback_port: vault_proxy_addr
                        .as_deref()
                        .and_then(parse_loopback_proxy_port),
                    unix_socket: Some(self.node.socket_path()),
                },
                NetScope::Full => SandboxNetPolicy::Full,
            };
            Some(ScopedPolicy {
                cwd: cwd.clone(),
                mounts,
                net,
            })
        } else {
            None
        };

        // Collect every sensitive value injected into child env for automatic PTY echo redaction.
        let mut redacted_secrets: Vec<String> = vec![proc_token.as_str().to_string()];
        for (env_key, secret_val) in &injected_secrets {
            kernel_env.push((env_key.clone(), secret_val.as_str().to_string()));
            redacted_secrets.push(secret_val.as_str().to_string());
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
                    sandbox_policy.as_ref(),
                )
                .map_err(|e| {
                    self.runtime.proc_tokens().revoke(instance);
                    KernelError::eperm(e.to_string())
                })?;
                for (k, v) in kernel_env {
                    spec.env.insert(k.into(), v.into());
                }
                if req.sandboxed {
                    self.runtime.register_sandboxed_pty(
                        instance.proc_id,
                        env!("CARGO_PKG_VERSION"),
                        &redacted_secrets,
                    );
                } else {
                    for (k, v) in self.runtime.register_pty_with_redactions(
                        instance.proc_id,
                        env!("CARGO_PKG_VERSION"),
                        &redacted_secrets,
                    ) {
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
                        self.runtime.proc_tokens().revoke(instance);
                        self.runtime.remove_proc(instance.proc_id);
                        return Err(KernelError::einternal(format!("PTY spawn failed: {err}")));
                    }
                };
                let pump_stream = match handle.attach(ViewerId(0), ViewerRole::Observer).await {
                    Ok(att) => att,
                    Err(err) => {
                        self.runtime.proc_tokens().revoke(instance);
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
                let env_refs: Vec<(&str, String)> = kernel_env
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.clone()))
                    .collect();
                let (handle, pid, pgid, exit_rx) = PipeHandle::spawn_with_kernel_env(
                    &req.program,
                    &req.args,
                    &cwd,
                    &req.env,
                    &env_refs,
                    sandbox_policy,
                )
                .map_err(|err| {
                    self.runtime.proc_tokens().revoke(instance);
                    match err.kind() {
                        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::PermissionDenied => {
                            KernelError::eperm(err.to_string())
                        }
                        _ => KernelError::einternal(format!("pipe spawn failed: {err}")),
                    }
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
                    pending_exit_reason: None,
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

    pub(super) fn record_proc_exit(
        &self,
        instance: ProcInstance,
        code: Option<i32>,
        reason: ExitReason,
    ) {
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
            let effective_reason = live.pending_exit_reason.unwrap_or(reason);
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
        // Immediately revoke the proc's two-phase `OCTOII_TOKEN` on exit.
        self.runtime.proc_tokens().revoke(instance);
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

    pub(super) async fn stop_proc(
        &self,
        target: ProcInstance,
        signal: StopSignal,
        cascade: bool,
    ) -> Result<Vec<ProcInstance>, KernelError> {
        self.stop_proc_with_reason(target, signal, cascade, ExitReason::StoppedByCaller)
            .await
    }

    pub(super) async fn stop_proc_with_reason(
        &self,
        target: ProcInstance,
        signal: StopSignal,
        cascade: bool,
        exit_reason: ExitReason,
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
            let mark_exit_reason = signal != StopSignal::Interrupt;
            set.into_iter()
                .filter_map(|inst| {
                    guard.procs.get_mut(&inst).map(|p| {
                        let is_terminal = p.view.state.is_terminal();
                        if mark_exit_reason && !is_terminal {
                            p.pending_exit_reason = Some(exit_reason);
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

    pub(super) async fn read_proc(
        &self,
        target: ProcInstance,
        history_lines: u16,
    ) -> Result<ProcReadSnapshot, KernelError> {
        let handle = self.proc_pty_handle(target)?;
        let clamped_history = usize::from(history_lines.min(MAX_READ_HISTORY_LINES));
        let screen = tokio::task::spawn_blocking(move || handle.read_screen(clamped_history))
            .await
            .map_err(|e| KernelError::einternal(e.to_string()))?;

        let (
            last_resume_tool,
            last_resume_id,
            last_command_output,
            last_command_exit_code,
            last_region_output,
        ) = self
            .runtime
            .pty_pipeline(target.proc_id)
            .and_then(|pipe| {
                pipe.lock().ok().map(|g| {
                    let (tool, id) = g
                        .last_resume()
                        .map(|(tool, id)| {
                            (
                                (!tool.is_empty()).then_some(tool),
                                (!id.is_empty()).then_some(id),
                            )
                        })
                        .unwrap_or((None, None));
                    (
                        tool,
                        id,
                        g.last_command_output(),
                        g.last_command_exit_code(),
                        g.last_region_output(),
                    )
                })
            })
            .unwrap_or((None, None, None, None, None));

        Ok(ProcReadSnapshot {
            target,
            cols: screen.cols,
            rows: screen.rows,
            in_alt_screen: screen.alt_screen,
            visible_text: screen.visible_text,
            history_tail: screen.history_tail,
            last_resume_tool,
            last_resume_id,
            last_command_output,
            last_command_exit_code,
            last_region_output,
        })
    }

    pub(super) async fn grep_proc(
        &self,
        target: ProcInstance,
        query: GrepQuery,
    ) -> Result<Vec<GrepMatch>, KernelError> {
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

    pub(super) fn pause_or_resume_proc(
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

    pub(super) async fn wait_procs(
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
}

/// Maps a Vault `secret_ref` (e.g. `openai_api_key` or `github-token`) into a safe
/// uppercase ASCII environment variable name (`OCTOII_SECRET_OPENAI_API_KEY`).
fn secret_ref_to_env_name(secret_ref: &str) -> Result<String, KernelError> {
    if secret_ref.is_empty() || secret_ref.len() > 64 {
        return Err(KernelError::eperm("invalid secret_ref length"));
    }
    let mut suffix = String::with_capacity(secret_ref.len());
    for ch in secret_ref.chars() {
        if ch.is_ascii_alphanumeric() {
            suffix.push(ch.to_ascii_uppercase());
        } else if matches!(ch, '_' | '-' | '.') {
            suffix.push('_');
        } else {
            return Err(KernelError::eperm(format!(
                "invalid character '{ch}' in secret_ref"
            )));
        }
    }
    Ok(format!("OCTOII_SECRET_{suffix}"))
}

fn parse_loopback_proxy_port(addr: &str) -> Option<u16> {
    let stripped = addr
        .strip_prefix("http://")
        .or_else(|| addr.strip_prefix("https://"))
        .unwrap_or(addr);
    let host_port = stripped.split('/').next()?;
    let (_, port_str) = host_port.rsplit_once(':')?;
    port_str.parse::<u16>().ok()
}
