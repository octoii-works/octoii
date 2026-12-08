use crate::error::DaemonError;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsString,
    io,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

use octoii_ai::models::Models;
use octoii_protocol::window::WindowError;
use octoii_runtime::{
    BuiltinModel, HostClock,
    profile::{CredentialKey, CredentialStore},
};
use octoii_term::{
    ControlPrincipal, HolderAuthToken, InjectorPrincipal, KeyInput, LaunchError, TermError,
    TermHandle, TermId, TermManager, TermState, TerminalAttachment as PtyAttachment,
};
use std::sync::{Arc, atomic::AtomicUsize};
use tokio::sync::{Mutex, broadcast, watch};
use {
    crate::exec::LocalProcState,
    octoii_core::{
        AccountSource, CallerPrincipal, Cascade, DispatchId, DriverAdmission, DriverKind,
        ExecutorEntrance, ForkDestination, GateError, Kernel, KernelSnapshot, Operation,
        ProcClaims, ProcDriver, ProcHost, ProcId, ProcInstance, ProcKind, ProcRecord, ProcRef,
        ProcState, ProcTarget, ProcToken, PtySize, SessionId, SessionRecord, SpawnRequest,
        TerminalKey, TerminalSurface, ViewerId, ViewerRole, WaitMode, WorkspaceId,
        WorkspaceRegistration,
    },
    octoii_protocol::syscall::{EntryPage, Syscall, SyscallReply},
};
use {
    octoii_protocol::rpc::RpcCredential,
    octoii_protocol::settings::{ModelInfo, ModelProfile, ModelSelection},
};

use crate::{
    hub::{
        entry_stream::{EntryTail, EventHub},
        search::EntryIndex,
    },
    state::{LocalBinding, PendingDispatch, ProcCredentialRecord, StateStore, host_error},
};
mod approval_commands;
mod artifacts;
mod attachments;
mod automation;
mod browser_auth;
mod browser_evidence;
pub(crate) mod browser_port;
pub(crate) mod drivers;
mod health;
pub(crate) mod host_browser;
mod host_catalog;
pub(crate) mod host_chrome;
mod host_chrome_cleanup;
mod idle;
mod memory;
mod operations;
#[path = "../peer_management.rs"]
pub(crate) mod peer_management;
mod pty_snapshots;
mod repo_fingerprint;
#[cfg(test)]
mod runtime_regressions;
mod schedule;
mod settings;
mod state;
mod terminal_activity;
#[cfg(test)]
pub(crate) mod test_hub;
mod upgrade;
mod wake;
mod worktrees;
use browser_auth::browser_unavailable;
use drivers::{profiles, pty, remote_receiver, terminal};

use {
    self::drivers::StructuredProc,
    octoii_core::{NoticeKind, SendReceipt},
};

type Result<T> = std::result::Result<T, DaemonError>;
#[path = "delivery.rs"]
mod delivery;
#[path = "exec_exits.rs"]
mod exec_exits;
#[cfg(test)]
#[path = "exec_golden.rs"]
mod exec_golden;
#[path = "../state/relocate_workspace.rs"]
mod relocate_workspace;
#[cfg(test)]
mod remote_terminal_golden;
#[path = "../rpc/tool_gateway.rs"]
pub(crate) mod tool_gateway;
#[path = "../rpc/window_blocks.rs"]
mod window_blocks;
#[path = "../rpc/window_scenes.rs"]
mod window_scenes;
use tool_gateway::ToolGateway;
const TOKEN_TTL_MS: u64 = 60 * 60 * 1000;
const BEARER_ACTIVATION_MS: u64 = 15_000;
const MAX_PENDING_BEARER_WAITERS: usize = 16;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(8);

pub(crate) struct ProcManager {
    state: Rc<Mutex<State>>,
    active_local_procs: Arc<AtomicUsize>,
    host_browsers: host_browser::HostBrowsers,
    browser_ports: browser_port::PortLeasePool,
    clock: HostClock,
    host_secret: HolderAuthToken,
    operator_signer: ed25519_dalek::SigningKey,
    peers: peer_management::PeerManager,
    socket: PathBuf,
    active_terminal: watch::Sender<Option<ActiveTerminal>>,
    release_restart: watch::Sender<()>,
    release_install: Mutex<()>,
    exec_endpoint: Option<crate::exec_peer::ExecEndpoint>,
    started_ms: u64,
}

pub(crate) struct ApprovalDispatchGate {
    state: Weak<Mutex<State>>,
    session: SessionId,
    instance: ProcInstance,
    generation: u64,
    dispatch: PendingDispatch,
}

impl ApprovalDispatchGate {
    pub(crate) async fn verify(mut self) -> Result<()> {
        let state = self.state.upgrade().ok_or(GateError::Stopping)?;
        let state = state.lock().await;
        state.ensure_session_writer(self.session)?;
        if state.kernel.proc(self.instance)?.state != ProcState::Running
            || state.checkout_generation(self.session)? != self.generation
            || state.kernel.is_stopping(self.instance)
        {
            return Err(GateError::Expired.into());
        }
        state.store.check_dispatch_start(&mut self.dispatch).await
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ActiveTerminal {
    pub(crate) owner: ProcInstance,
    viewer: ViewerId,
    generation: u64,
}

struct State {
    kernel: Kernel,
    manager: Weak<ProcManager>,
    browser_cleanup_at_ms: u64,
    window: Weak<crate::rpc::window::WindowService>,
    host_directory: crate::exec_peer::HostDirectory,
    mesh_endpoint: Option<crate::exec_peer::ExecEndpoint>,
    peer_grants: crate::exec_peer::grants::ExecPeerGrants,
    profile_root: PathBuf,
    applied_script_graph: Option<[u8; 32]>,
    script_retry_ms: u64,
    schedule_workers: Arc<tokio::sync::Semaphore>,
    #[cfg(test)]
    schedule_vm_delay: Option<(tokio::sync::oneshot::Sender<()>, Duration)>,
    active_schedules: Rc<
        std::cell::RefCell<
            std::collections::BTreeSet<(SessionId, octoii_core::schedule::ScheduleId)>,
        >,
    >,
    models: Option<(Arc<Models>, String)>,
    store: StateStore,
    pty: Rc<Mutex<pty::PtyDriver>>,
    terms: BTreeMap<ProcInstance, HeldTerminal>,
    terminal_activity: terminal_activity::ActivityHub,
    index: EntryIndex,
    delivery: delivery::DeliveryPoll,
    exec_receivers: remote_receiver::ExecReceivers,
    exec_exits: Rc<Mutex<exec_exits::ExecExits>>,
    receiver_workspaces: remote_receiver::ReceiverWorkspaces,
    tool_state: Weak<Mutex<State>>,
    tool_socket: PathBuf,
    clock: HostClock,

    structured: BTreeMap<ProcInstance, StructuredProc>,
    worktrees: Rc<Mutex<worktrees::Worktrees>>,
    idle_since: BTreeMap<ProcInstance, u64>,
    entry_sources: EventHub,
    bearers: BTreeMap<[u8; 32], ProcClaims>,
    pending_bearers: PendingBearers,
    viewers: BTreeMap<(ProcInstance, u64), ViewerGrant>,
    remote_terminals: BTreeMap<(ProcInstance, u64), Weak<drivers::remote_terminal::RemoteTerminal>>,
    next_viewer: u64,
    active_local_procs: Arc<AtomicUsize>,
    session_health: health::SessionHealthTable,
    workspace_pending: Option<WorkspaceId>,
    local_stops: std::collections::BTreeSet<ProcInstance>,
    local_outcomes: BTreeMap<ProcInstance, health::LocalOutcome>,
    interrupted: std::collections::BTreeSet<ProcInstance>,
    changes: broadcast::Sender<ProcRecord>,
}

/// Owns the state guard across a staged operation so slow effects can run
/// between an admission and a fresh validation of the current state.
struct LockedState<'a> {
    state: &'a Mutex<State>,
    guard: Option<tokio::sync::MutexGuard<'a, State>>,
}

impl<'a> LockedState<'a> {
    async fn lock(state: &'a Mutex<State>) -> Self {
        Self {
            state,
            guard: Some(state.lock().await),
        }
    }

    async fn unlocked<T>(&mut self, work: impl Future<Output = T>) -> T {
        drop(self.guard.take());
        let result = work.await;
        self.guard = Some(self.state.lock().await);
        result
    }
}

impl Deref for LockedState<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        self.guard.as_deref().expect("State guard is held")
    }
}

impl DerefMut for LockedState<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.guard.as_deref_mut().expect("State guard is held")
    }
}

#[derive(Clone, Default)]
struct PendingBearers(Rc<RefCell<BTreeMap<[u8; 32], PendingBearer>>>);

struct BearerActivation {
    claims: ProcClaims,
    deadline_ms: u64,
}

struct PendingBearer {
    activation: Rc<BearerActivation>,
    ready: watch::Sender<()>,
}

/// Owns the exact pending slot, independently of the manager lock. In
/// particular a cancelled spawn can drop it while the State guard is held.
struct PendingBearerRegistration {
    registry: PendingBearers,
    digest: [u8; 32],
    activation: Rc<BearerActivation>,
}

impl Drop for PendingBearerRegistration {
    fn drop(&mut self) {
        self.registry.take(self);
    }
}

impl PendingBearers {
    fn register(
        &self,
        credential: &ProcCredentialRecord,
        deadline_ms: u64,
    ) -> Result<PendingBearerRegistration> {
        let mut entries = self.0.borrow_mut();
        if entries.contains_key(&credential.digest)
            || entries
                .values()
                .any(|pending| pending.activation.claims.instance == credential.claims.instance)
        {
            return Err(GateError::AlreadyExists.into());
        }
        let activation = Rc::new(BearerActivation {
            claims: credential.claims.clone(),
            deadline_ms,
        });
        entries.insert(
            credential.digest,
            PendingBearer {
                activation: activation.clone(),
                ready: watch::channel(()).0,
            },
        );
        Ok(PendingBearerRegistration {
            registry: self.clone(),
            digest: credential.digest,
            activation,
        })
    }

    fn subscribe(
        &self,
        digest: &[u8; 32],
        now_ms: u64,
    ) -> Result<(Rc<BearerActivation>, watch::Receiver<()>)> {
        let mut entries = self.0.borrow_mut();
        let pending = entries.get(digest).ok_or(DaemonError::Unauthorized)?;
        if pending.activation.deadline_ms <= now_ms {
            entries.remove(digest);
            return Err(GateError::Expired.into());
        }
        if pending.ready.receiver_count() >= MAX_PENDING_BEARER_WAITERS {
            return Err(GateError::InvalidRequest(
                "too many requests waiting for this process credential to activate".into(),
            )
            .into());
        }
        Ok((pending.activation.clone(), pending.ready.subscribe()))
    }

    fn take(&self, registration: &PendingBearerRegistration) -> Option<PendingBearer> {
        let mut entries = self.0.borrow_mut();
        let pending = entries.get(&registration.digest)?;
        if !Rc::ptr_eq(&pending.activation, &registration.activation) {
            return None;
        }
        entries.remove(&registration.digest)
    }

    fn cancel_instance(&self, instance: ProcInstance) {
        self.0
            .borrow_mut()
            .retain(|_, pending| pending.activation.claims.instance != instance);
    }

    fn expire(&self, now_ms: u64) {
        self.0
            .borrow_mut()
            .retain(|_, pending| pending.activation.deadline_ms > now_ms);
    }
}

struct HeldTerminal {
    handle: TermHandle,
    binding: LocalProcState,
    pgid: i32,
    credential: Option<ProcCredentialRecord>,
    checkpoint_position: Option<(u64, u64)>,
    credential_binding_write: std::sync::Weak<()>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ViewerGrant {
    principal: CallerPrincipal,
    generation: u64,
}

pub(crate) struct Attached {
    pub(crate) reply: octoii_core::TerminalAttachment,
    pub(crate) terminal: PtyAttachment,
    pub(crate) handle: TermHandle,
    pub(crate) principal: CallerPrincipal,
    pub(crate) operation: Operation,
}

impl ProcManager {
    pub(crate) async fn open(
        profile: &crate::LocalProfile,
        socket: PathBuf,
        models: Option<(Arc<Models>, String)>,
    ) -> Result<Self> {
        let store = StateStore::open(profile).await?;
        Self::open_with_store(profile, socket, models, store).await
    }

    async fn open_with_store(
        profile: &crate::LocalProfile,
        socket: PathBuf,
        models: Option<(Arc<Models>, String)>,
        store: StateStore,
    ) -> Result<Self> {
        let directory = profile.directory().canonicalize().map_err(host_error)?;
        let host = profile.host_id();
        let kernel = store.load_kernel(host).await?;
        let host_directory = crate::exec_peer::HostDirectory::default();
        host_directory
            .replace(store.host_contacts().await?)
            .map_err(host_error)?;
        let credentials = profile.credential_store();
        let pty = pty::PtyDriver::new(&directory, credentials.clone()).map_err(host_error)?;
        let worktrees = worktrees::Worktrees::open(&directory).map_err(host_error)?;
        let exec_exits =
            exec_exits::ExecExits::open(&directory, profile.device_signer()).map_err(host_error)?;
        let clock = profile.clock();
        let active_local_procs = Arc::new(AtomicUsize::new(0));
        let state = Rc::new_cyclic(|weak| {
            Mutex::new(State {
                kernel,
                manager: Weak::new(),
                browser_cleanup_at_ms: 0,
                window: Weak::new(),
                profile_root: directory.clone(),
                applied_script_graph: None,
                script_retry_ms: 0,
                schedule_workers: Arc::new(tokio::sync::Semaphore::new(2)),
                #[cfg(test)]
                schedule_vm_delay: None,
                active_schedules: Default::default(),
                host_directory,
                mesh_endpoint: None,
                peer_grants: crate::exec_peer::grants::ExecPeerGrants::new(profile),
                models,
                store,
                pty: Rc::new(Mutex::new(pty)),
                terms: BTreeMap::new(),
                terminal_activity: terminal_activity::ActivityHub::default(),
                index: EntryIndex::default(),
                delivery: delivery::DeliveryPoll::default(),
                exec_receivers: remote_receiver::ExecReceivers::default(),
                exec_exits: Rc::new(Mutex::new(exec_exits)),
                receiver_workspaces: Default::default(),
                tool_state: weak.clone(),
                tool_socket: socket.clone(),
                clock: clock.clone(),

                structured: BTreeMap::new(),
                worktrees: Rc::new(Mutex::new(worktrees)),
                idle_since: BTreeMap::new(),
                entry_sources: EventHub::default(),
                bearers: BTreeMap::new(),
                pending_bearers: PendingBearers::default(),
                viewers: BTreeMap::new(),
                remote_terminals: BTreeMap::new(),
                next_viewer: 1,
                active_local_procs: active_local_procs.clone(),
                session_health: health::SessionHealthTable::new(
                    profile.device_id().to_ed25519_bytes(),
                ),
                workspace_pending: None,
                local_stops: Default::default(),
                local_outcomes: BTreeMap::new(),
                interrupted: std::collections::BTreeSet::new(),
                changes: broadcast::channel(256).0,
            })
        });
        {
            let mut state = state.lock().await;
            state.recover(clock.now_ms()).await?;
            state.update_active_local_procs();
        }
        Ok(Self {
            state,
            active_local_procs,
            host_browsers: host_browser::HostBrowsers::default(),
            browser_ports: Default::default(),
            clock,
            host_secret: host_secret(CredentialKey::host(&directory), credentials.as_ref())?,
            operator_signer: profile.device_signer(),
            peers: peer_management::PeerManager::new(profile),
            socket,
            active_terminal: watch::channel(None).0,
            release_restart: watch::channel(()).0,
            release_install: Mutex::new(()),
            exec_endpoint: None,
            started_ms: profile.clock().now_ms(),
        })
    }

    pub(crate) fn exec_endpoint(&self) -> Option<&crate::exec_peer::ExecEndpoint> {
        self.exec_endpoint.as_ref()
    }

    pub(crate) async fn install_window(
        self: &Rc<Self>,
        window: &Rc<crate::rpc::window::WindowService>,
    ) {
        let mut state = self.state.lock().await;
        state.manager = Rc::downgrade(self);
        state.window = Rc::downgrade(window);
    }

    pub(crate) fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) async fn principal(&self, credential: RpcCredential) -> Result<CallerPrincipal> {
        match &credential {
            RpcCredential::Host(bytes)
                if self
                    .host_secret
                    .matches(&HolderAuthToken::from_bytes(*bytes)) =>
            {
                Ok(CallerPrincipal::human_root())
            }
            RpcCredential::Host(_) | RpcCredential::Window(_) => Err(DaemonError::Unauthorized),
            RpcCredential::Proc(token) => {
                let digest = digest(token);
                let (registry, activation, mut ready) = {
                    let state = self.state.lock().await;
                    let now = self.now();
                    if let Some(claims) = state.bearers.get(&digest) {
                        return authenticated_claims(claims, now);
                    }
                    let registry = state.pending_bearers.clone();
                    let (activation, ready) = registry.subscribe(&digest, now)?;
                    (registry, activation, ready)
                };
                // Gate authority starts only after the exact Running record is durable.
                let notified = tokio::select! {
                    _ = self.clock.sleep_until(activation.deadline_ms) => None,
                    result = ready.changed() => Some(result),
                };
                let now = self.now();
                if now >= activation.deadline_ms {
                    registry.expire(now);
                    return Err(GateError::Expired.into());
                }
                notified
                    .ok_or(GateError::Expired)?
                    .map_err(|_| DaemonError::Unauthorized)?;
                let state = self.state.lock().await;
                let now = self.now();
                if now >= activation.deadline_ms {
                    return Err(GateError::Expired.into());
                }
                let claims = state
                    .bearers
                    .get(&digest)
                    .filter(|claims| **claims == activation.claims)
                    .ok_or(DaemonError::Unauthorized)?;
                authenticated_claims(claims, now)
            }
        }
    }

    pub(crate) fn active_terminal(&self) -> watch::Receiver<Option<ActiveTerminal>> {
        self.active_terminal.subscribe()
    }

    pub(crate) async fn authorize_ui(
        &self,
        principal: &CallerPrincipal,
        operation: Operation,
    ) -> std::result::Result<(), WindowError> {
        self.state
            .lock()
            .await
            .kernel
            .authorize(principal, operation, self.now())
            .map_err(WindowError::Gate)
    }

    pub(crate) async fn open_entries(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<EntryTail> {
        let mut state = self.state.lock().await;
        let record = state.agent_proc(principal, target, self.now())?;
        if !record.driver.has_entries() {
            return Err(
                GateError::Unsupported("this Proc has no structured entries".into()).into(),
            );
        }
        Ok(state
            .entry_sources
            .subscribe(principal.clone(), target, after))
    }

    pub(crate) async fn check_entries(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
    ) -> Result<bool> {
        let state = self.state.lock().await;
        Ok(state
            .agent_proc(principal, target, self.now())?
            .state
            .is_terminal())
    }

    pub(crate) async fn entry_page(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<(EntryPage, bool)> {
        let state = self.state.lock().await;
        let record = state.agent_proc(principal, target, self.now())?;
        let page = state.store.entries(record, after).await?;
        Ok((page, record.state.is_terminal()))
    }

    pub(crate) async fn window_model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
        active_window: watch::Receiver<()>,
    ) -> Result<Option<ModelInfo>> {
        let state = self.state.lock().await;
        if active_window.has_changed().unwrap_or(true) {
            return Err(DaemonError::Unauthorized);
        }
        let principal = CallerPrincipal::human_root();
        let operation = if selection.is_some() {
            Operation::ConfigureProc(target)
        } else {
            Operation::ReadProc(target)
        };
        state.kernel.authorize(&principal, operation, self.now())?;
        let record = state.kernel.proc(target)?;
        let builtin = record.host == state.kernel.host()
            && record.kind == ProcKind::Agent
            && record.driver == DriverKind::Builtin;
        if !builtin {
            return if selection.is_some() {
                Err(
                    GateError::Unsupported("model selection requires a local Builtin agent".into())
                        .into(),
                )
            } else {
                Ok(None)
            };
        }
        let session = state.structured.get(&target);
        let model = match (&selection, session) {
            (Some(_), Some(StructuredProc::Idle(session)))
                if record.state == ProcState::Idle && !session.is_closed() =>
            {
                state.ensure_writer()?;
                state.checkout_generation(record.session_id)?;
                session.model.as_ref()
            }
            (Some(_), _) => return Err(GateError::InvalidTransition.into()),
            (None, Some(StructuredProc::Idle(session))) => session.model.as_ref(),
            (None, Some(StructuredProc::Running { model, .. })) => model.as_ref(),
            (None, _) => None,
        };
        let Some(model) = model else {
            return if selection.is_some() {
                Err(GateError::InvalidTransition.into())
            } else {
                Ok(None)
            };
        };
        if let Some(selection) = selection {
            model
                .select(&selection.reference, selection.effort)
                .map_err(|error| GateError::InvalidRequest(error.to_string()))?;
        }
        let (reference, effort, context_percent) = model.selection();
        let choices = model
            .choices()
            .into_iter()
            .map(|choice| ModelProfile {
                reference: choice.reference(),
                efforts: BuiltinModel::efforts(&choice),
                label: choice.name,
            })
            .collect();
        Ok(Some(ModelInfo {
            selected: ModelSelection { reference, effort },
            choices,
            context_percent,
        }))
    }

    pub(crate) async fn window_cancel_turn(
        &self,
        target: ProcInstance,
        dispatch: DispatchId,
        active_window: watch::Receiver<()>,
    ) -> Result<SyscallReply> {
        let state = self.state.lock().await;
        if active_window.has_changed().unwrap_or(true) {
            return Err(DaemonError::Unauthorized);
        }
        state.ensure_writer()?;
        state.authorize_composer(
            &CallerPrincipal::human_root(),
            target,
            Operation::KillProc,
            self.now(),
        )?;
        let record = state.kernel.proc(target)?;
        state.checkout_generation(record.session_id)?;
        let Some(StructuredProc::Running {
            task,
            dispatch: active,
            cancel: Some(cancel),
            ..
        }) = state.structured.get(&target)
        else {
            return Err(GateError::InvalidTransition.into());
        };
        if active.id != dispatch || task.is_finished() || state.kernel.is_stopping(target) {
            return Err(GateError::InvalidTransition.into());
        }
        cancel
            .send(true)
            .map_err(|_| GateError::InvalidTransition)?;
        Ok(SyscallReply::Ack)
    }

    pub(crate) async fn call(
        &self,
        principal: &CallerPrincipal,
        syscall: Syscall,
    ) -> Result<SyscallReply> {
        Box::pin(self.dispatch_syscall(principal, syscall)).await
    }

    async fn dispatch_syscall(
        &self,
        principal: &CallerPrincipal,
        syscall: Syscall,
    ) -> Result<SyscallReply> {
        match syscall {
            Syscall::Browser { request } => Box::pin(self.browser_request(principal, request))
                .await
                .map(SyscallReply::Browser),
            Syscall::Preferences => {
                let state = self.state.lock().await;
                state
                    .kernel
                    .authorize(principal, Operation::ListSessions, self.now())?;
                Ok(SyscallReply::Preferences(state.store.preferences().await?))
            }
            Syscall::SetPreferences(preferences) => {
                if !principal.is_human() {
                    return Err(GateError::Unauthorized.into());
                }
                let state = self.state.lock().await;
                state.ensure_writer()?;
                state.store.set_preferences(&preferences).await?;
                Ok(SyscallReply::Preferences(preferences))
            }
            Syscall::Settings { request } => self.settings(principal, request).await,
            Syscall::CheckConfig { write_declarations } => self
                .check_script_config(principal, write_declarations)
                .await
                .map(Box::new)
                .map(SyscallReply::CheckedConfig),
            Syscall::ScriptEdit { path, contents } => {
                self.state
                    .lock()
                    .await
                    .request_script_edit(principal, path, contents, self.now())
                    .await
            }
            Syscall::ApprovedConfig => {
                if !principal.is_human() {
                    return Err(GateError::Unauthorized.into());
                }
                let config = self.state.lock().await.store.approved_config().await?;
                let response = config
                    .as_ref()
                    .map(serde_json::to_vec)
                    .transpose()
                    .map_err(host_error)?;
                Ok(SyscallReply::ApprovedConfig(response))
            }
            Syscall::ApproveConfig { digest } => {
                self.approve_script_config(principal, digest).await
            }
            Syscall::HostStatus => {
                let state = self.state.lock().await;
                state
                    .kernel
                    .authorize(principal, Operation::ReadPeers, self.now())?;
                let working = state.working_count();
                let local = state.kernel.host();
                let peers = state
                    .host_profiles()
                    .await?
                    .into_iter()
                    .filter(|profile| profile.host_id != local)
                    .collect();
                Ok(SyscallReply::HostStatus(
                    octoii_protocol::syscall::HostStatus { working, peers },
                ))
            }
            Syscall::Peer { request } => self.peer(principal, request).await,
            Syscall::Memory { request } => {
                let reply = self
                    .state
                    .lock()
                    .await
                    .memory(principal, request, self.now())
                    .await?;
                Ok(SyscallReply::Memory(reply))
            }
            Syscall::ReviewApproval { ticket } => {
                self.review_operator_approval(principal, &ticket).await
            }
            Syscall::DecideApproval {
                ticket,
                approved,
                review_digest,
            } => {
                self.decide_operator_approval(principal, &ticket, approved, review_digest)
                    .await
            }
            Syscall::SpawnRemote(spec) => self.spawn_remote_command(principal, spec).await,
            Syscall::ReadWorktreeDiff { target } => {
                self.read_remote_worktree_diff(principal, &target).await
            }
            Syscall::ExecuteProc { code } => {
                let gateway = ToolGateway {
                    state: Rc::downgrade(&self.state),
                    principal: principal.clone(),
                    clock: self.clock.clone(),
                };
                let json = gateway.execute(&code).await?.to_string();
                Ok(SyscallReply::ToolValue { json })
            }
            Syscall::Wait {
                targets,
                mode,
                timeout_ms,
            } => {
                operations::wait(
                    &self.state,
                    principal,
                    &targets,
                    mode,
                    timeout_ms,
                    self.clock.clone(),
                )
                .await
            }
            Syscall::Stop { target, cascade } => self.stop_proc(principal, &target, cascade).await,
            Syscall::ReadArtifact {
                session,
                host,
                digest,
            } => self.read_artifact(principal, session, host, digest).await,
            Syscall::Read {
                target,
                since,
                history_lines,
            } => {
                let mut state = self.state.lock().await;
                let instance =
                    state.resolve(principal, &target, Operation::ReadProc, self.now())?;
                let proc = state.kernel.proc(instance)?;
                if proc.driver == DriverKind::RemoteTerminal {
                    drop(state);
                    self.read_remote_terminal(principal, instance, since, history_lines)
                        .await
                } else if proc.host != state.kernel.host() {
                    drop(state);
                    self.read_remote_command(principal, instance, since).await
                } else {
                    state
                        .read(principal, instance, since, history_lines, self.now())
                        .await
                }
            }
            Syscall::Send {
                target,
                text,
                artifacts,
                fresh,
                wait,
            } => {
                let remote = if let ProcTarget::Ref(reference) = &target {
                    let state = self.state.lock().await;
                    state
                        .resolve(principal, reference, Operation::ReadProc, self.now())
                        .ok()
                        .filter(|&instance| {
                            state
                                .kernel
                                .proc(instance)
                                .is_ok_and(|proc| proc.host != state.kernel.host())
                        })
                } else {
                    None
                };
                if let Some(instance) = remote {
                    if fresh || !artifacts.is_empty() {
                        return Err(GateError::Unsupported(
                            "remote terminal input does not support fresh context or artifacts"
                                .into(),
                        )
                        .into());
                    }
                    return operations::send_remote(self, principal, instance, &text, wait).await;
                }
                operations::send(
                    &self.state,
                    principal,
                    target,
                    &text,
                    &artifacts,
                    (fresh, wait),
                    self.clock.clone(),
                )
                .await
            }
            Syscall::Interrupt { target } => {
                let (_, handle) = self
                    .target(principal, &target, Operation::ControlProc)
                    .await?;
                handle
                    .interrupt(ControlPrincipal::authorized_by_host())
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::Ack)
            }
            Syscall::Detach {
                target,
                viewer,
                attachment_gen,
            } => {
                if !self
                    .detach_remote_terminal(principal, target, viewer, attachment_gen)
                    .await?
                {
                    self.detach(principal, target, viewer, attachment_gen)
                        .await?;
                }
                Ok(SyscallReply::Ack)
            }
            Syscall::SetOwner {
                target,
                viewer,
                attachment_gen,
            } => {
                let handle = self
                    .viewer(principal, target, viewer, attachment_gen)
                    .await?;
                let epoch = handle
                    .set_owner(octoii_term::ViewerId(viewer.0), attachment_gen)
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::OwnerEpoch(epoch))
            }
            Syscall::Keys {
                target,
                viewer,
                attachment_gen,
                owner_epoch,
                keys,
            } => {
                if let Some(terminal) = self
                    .remote_terminal_control(principal, target, viewer, attachment_gen, owner_epoch)
                    .await?
                {
                    return Ok(SyscallReply::Sent(terminal.keys(self, keys).await?));
                }
                let handle = self
                    .viewer(principal, target, viewer, attachment_gen)
                    .await?;
                let keys = keys.into_iter().map(term_key).collect::<Vec<_>>();
                let receipt = handle
                    .send_keys(
                        octoii_term::ViewerId(viewer.0),
                        attachment_gen,
                        owner_epoch,
                        &keys,
                    )
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::Sent(terminal::send_receipt(receipt)))
            }
            Syscall::Resize {
                target,
                viewer,
                attachment_gen,
                owner_epoch,
                size,
            } => {
                if let Some(terminal) = self
                    .remote_terminal_control(principal, target, viewer, attachment_gen, owner_epoch)
                    .await?
                {
                    terminal.resize(self, size).await?;
                    return Ok(SyscallReply::Ack);
                }
                let handle = self
                    .viewer(principal, target, viewer, attachment_gen)
                    .await?;
                handle
                    .resize(
                        octoii_term::ViewerId(viewer.0),
                        attachment_gen,
                        owner_epoch,
                        pty::term_size(size),
                    )
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::Ack)
            }
            syscall => {
                let state = self.state.clone();
                let principal = principal.clone();
                let socket = self.socket.clone();
                let now = self.now();
                if matches!(
                    syscall,
                    Syscall::Spawn { .. }
                        | Syscall::SpawnWithPtySnapshots { .. }
                        | Syscall::SessionFork { .. }
                        | Syscall::SessionHandoff { .. }
                        | Syscall::Schedule { .. }
                ) {
                    // A disconnected request cannot leave a committed start or
                    // schedule reservation without an owner to reconcile it.
                    tokio::task::spawn_local(async move {
                        LockedState::lock(&state)
                            .await
                            .call(&principal, syscall, &socket, now)
                            .await
                    })
                    .await
                    .map_err(host_error)?
                } else {
                    Box::pin(
                        LockedState::lock(&state)
                            .await
                            .call(&principal, syscall, &socket, now),
                    )
                    .await
                }
            }
        }
    }

    async fn target(
        &self,
        principal: &CallerPrincipal,
        target: &ProcRef,
        operation: fn(ProcInstance) -> Operation,
    ) -> Result<(ProcInstance, TermHandle)> {
        let state = self.state.lock().await;
        let instance = state.resolve(principal, target, operation, self.now())?;
        if matches!(operation(instance), Operation::ControlProc(_)) {
            state.ensure_session_writer(state.kernel.proc(instance)?.session_id)?;
        }
        Ok((instance, state.handle(instance)?))
    }

    async fn viewer(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        viewer: ViewerId,
        generation: u64,
    ) -> Result<TermHandle> {
        let state = self.state.lock().await;
        state
            .kernel
            .authorize(principal, Operation::ControlProc(target), self.now())?;
        state.ensure_session_writer(state.kernel.proc(target)?.session_id)?;
        state.viewer(principal, target, viewer, generation)?;
        state.handle(target)
    }

    pub(crate) async fn attach(
        &self,
        principal: CallerPrincipal,
        target: &ProcRef,
        role: ViewerRole,
    ) -> Result<Attached> {
        self.attach_resolved(principal.clone(), role, |state, authorize| {
            state.resolve(&principal, target, authorize, self.now())
        })
        .await
    }

    async fn attach_resolved(
        &self,
        principal: CallerPrincipal,
        role: ViewerRole,
        resolve: impl FnOnce(&State, fn(ProcInstance) -> Operation) -> Result<ProcInstance>,
    ) -> Result<Attached> {
        let (instance, viewer, operation, handle) = {
            let mut state = self.state.lock().await;
            let authorize = match role {
                ViewerRole::Observer => Operation::ReadProc,
                ViewerRole::Controller => Operation::ControlProc,
            };
            let instance = resolve(&state, authorize)?;
            let viewer = ViewerId(state.next_viewer);
            state.next_viewer = state
                .next_viewer
                .checked_add(1)
                .ok_or_else(|| GateError::InvalidRequest("viewer identity exhausted".into()))?;
            (
                instance,
                viewer,
                authorize(instance),
                state.handle(instance)?,
            )
        };
        let terminal = tokio::time::timeout(
            ATTACH_TIMEOUT,
            terminal::PtyTerminal(&handle).attach(viewer, role),
        )
        .await
        .map_err(host_error)?
        .map_err(host_error)?;
        let ready = {
            let mut state = self.state.lock().await;
            state
                .kernel
                .authorize(&principal, operation, self.now())
                .map_err(DaemonError::Gate)
                .map(|()| {
                    state.viewers.insert(
                        (instance, viewer.0),
                        ViewerGrant {
                            principal: principal.clone(),
                            generation: terminal.attachment_gen,
                        },
                    );
                })
        };
        if let Err(error) = ready {
            let _ = terminal::PtyTerminal(&handle)
                .detach(viewer, terminal.attachment_gen)
                .await;
            return Err(error);
        }
        if terminal.owner_epoch.is_some() {
            self.active_terminal.send_replace(Some(ActiveTerminal {
                owner: instance,
                viewer,
                generation: terminal.attachment_gen,
            }));
        }
        let reply = octoii_core::TerminalAttachment {
            target: instance,
            viewer,
            attachment_gen: terminal.attachment_gen,
            owner_epoch: terminal.owner_epoch,
            size: PtySize {
                cols: terminal.snapshot.size.cols,
                rows: terminal.snapshot.size.rows,
            },
            stream_offset: terminal.snapshot.stream_offset,
            ansi: terminal.snapshot.ansi.clone(),
        };
        Ok(Attached {
            reply,
            terminal,
            handle,
            principal,
            operation,
        })
    }

    pub(crate) async fn can_stream(&self, attached: &Attached) -> bool {
        let state = self.state.lock().await;
        state
            .kernel
            .authorize(&attached.principal, attached.operation, self.now())
            .is_ok()
    }

    pub(crate) async fn detach(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        viewer: ViewerId,
        generation: u64,
    ) -> Result<()> {
        let handle = {
            let mut state = self.state.lock().await;
            state.viewer(principal, target, viewer, generation)?;
            state.viewers.remove(&(target, viewer.0));
            state.handle(target)?
        };
        let result = terminal::PtyTerminal(&handle)
            .detach(viewer, generation)
            .await
            .map_err(host_error);
        let current = ActiveTerminal {
            owner: target,
            viewer,
            generation,
        };
        self.active_terminal.send_if_modified(|active| {
            if *active == Some(current) {
                *active = None;
                true
            } else {
                false
            }
        });
        result
    }

    pub(crate) async fn tick(&self) {
        let now_ms = self.now();
        let ids = {
            let mut state = LockedState::lock(&self.state).await;
            state.reconcile_interrupted(now_ms).await;
            state
                .terms
                .keys()
                .chain(state.structured.keys())
                .copied()
                .collect::<Vec<_>>()
        };
        let mut checkpoints = Vec::new();
        for instance in ids {
            let mut state = self.state.lock().await;
            if let Err(error) = state.refresh(instance, now_ms).await {
                tracing::warn!(%error, proc = %instance.proc_id, "failed to reconcile native Proc");
                continue;
            }
            if let Some(terminal) = state.terms.get(&instance) {
                let position = terminal.checkpoint_position();
                if terminal.checkpoint_position != Some(position)
                    && terminal.credential_binding_write.strong_count() == 0
                {
                    checkpoints.push((
                        position,
                        state.store.binding_path(instance.proc_id),
                        terminal.handle.clone(),
                        terminal.binding_record(),
                    ));
                }
            }
        }

        if !checkpoints.is_empty() {
            // The maintenance task waits for this batch before scheduling the next.
            // Refresh and viewer authorization never wait on an 8 MiB recovery tape
            // being encoded or synced to disk.
            let completed = tokio::task::spawn_blocking(move || {
                let mut completed = Vec::new();
                for (position, path, handle, mut binding) in checkpoints {
                    binding.parser = handle.checkpoint();
                    match StateStore::write_binding_at(&path, &binding) {
                        Ok(()) => completed.push((binding.state.instance, position)),
                        Err(error) => {
                            tracing::warn!(%error, "failed to save native Proc checkpoint")
                        }
                    }
                }
                completed
            })
            .await;
            match completed {
                Ok(completed) => {
                    let mut state = self.state.lock().await;
                    for (instance, position) in completed {
                        if let Some(terminal) = state.terms.get_mut(&instance) {
                            terminal.checkpoint_position = Some(position);
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "native Proc checkpoint task failed"),
            }
        }
        let mut state = LockedState::lock(&self.state).await;
        state.recover_write_health(now_ms).await;
        state.retry_local_outcomes().await;
        state.store.retry_pending_rosters(now_ms).await;
        if state.ensure_writer().is_ok() {
            state.store.maintain_memory(now_ms).await;
            if let Err(error) = state.refresh_script_schedules(now_ms).await {
                tracing::warn!(%error, "approved script schedule reconciliation deferred");
            }
        }
        state.poll_deliveries(now_ms).await;
        state.reap_idle_children(now_ms).await;
        let receivers = state.exec_receivers.scopes();
        let exec_exits = state.exec_exits.clone();
        let replicas = state.store.exec_replicas();
        state.bearers.retain(|_, claims| claims.expires_ms > now_ms);
        state.pending_bearers.expire(self.now());
        if let Err(error) = state.refresh_index().await {
            tracing::debug!(%error, "entry index could not advance");
        }
        let cleanups = state.worktree_cleanup(now_ms);
        let prune_chrome = now_ms >= state.browser_cleanup_at_ms;
        if prune_chrome {
            state.browser_cleanup_at_ms = now_ms.saturating_add(30_000);
        }
        drop(state);
        if !receivers.is_empty()
            && let Err(error) = tokio::task::spawn_blocking(move || {
                remote_receiver::ExecReceivers::refresh(receivers)
            })
            .await
        {
            tracing::warn!(%error, "receiver maintenance worker stopped");
        }
        if let Some(replicas) = replicas {
            exec_exits.lock().await.reconcile(&replicas, now_ms).await;
        }
        self.reap_host_browsers().await;
        if prune_chrome {
            match tokio::task::spawn_blocking(move || host_chrome_cleanup::prune_stale(now_ms))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "could not clean stale Chromium profiles"),
                Err(error) => tracing::warn!(%error, "Chromium profile cleanup worker stopped"),
            }
        }
        for cleanup in cleanups {
            let instance = cleanup.instance();
            match cleanup.reap().await {
                Ok(true) => {
                    let worktrees = self.state.lock().await.worktrees.clone();
                    worktrees.lock().await.completed(instance);
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(proc = %instance.proc_id, %error, "owned Worktree cleanup deferred")
                }
            }
        }
    }
}

async fn deliver(handle: &TermHandle, text: &str) -> Result<octoii_core::SendReceipt> {
    let mode = octoii_term::DeliveryMode::PasteAndEnter {
        paste_gap: Duration::from_millis(80),
    };
    let receipt = handle
        .send_injected(InjectorPrincipal::authorized_by_host(), text, mode)
        .await
        .map_err(host_error)?;
    Ok(terminal::send_receipt(receipt))
}

pub(crate) fn window_error(error: DaemonError) -> WindowError {
    match error {
        DaemonError::Unauthorized => WindowError::Unauthorized,
        DaemonError::Window(error) => error,
        DaemonError::Gate(error) => WindowError::Gate(error),
        DaemonError::Store(error) => {
            WindowError::Store(octoii_client::wire_storage::storage_error(error))
        }
        DaemonError::Host { message } => WindowError::Host { message },
    }
}

enum Start {
    Existing(ExecutorEntrance),
    Fork(ForkDestination),
    SpawnWithPtySnapshots(SessionId),
}

impl Start {
    fn entrance(&self) -> ExecutorEntrance {
        match self {
            Self::Existing(entrance) => *entrance,
            Self::Fork(destination) => ExecutorEntrance::Fork(destination.source),
            Self::SpawnWithPtySnapshots(session) => ExecutorEntrance::Spawn(*session),
        }
    }
}

impl HeldTerminal {
    fn checkpoint_position(&self) -> (u64, u64) {
        let info = self.handle.info();
        (info.raw_offset, info.layout_epoch)
    }

    fn binding_record(&self) -> LocalBinding {
        LocalBinding {
            state: self.binding.clone(),
            pgid: self.pgid,
            credential: self.credential.clone(),
            parser: None,
        }
    }
}

fn make_injection(
    principal: &CallerPrincipal,
    record: &ProcRecord,
    request: &SpawnRequest,
    socket: &Path,
    now_ms: u64,
    launch: &mut octoii_term::TermSpawnSpec,
) -> Result<Option<ProcCredentialRecord>> {
    if record.kind != ProcKind::Agent {
        return Ok(None);
    }
    let token = ProcToken::from_bytes(rand::random());
    let mut claims = ProcClaims::pty(
        record.instance(),
        record.session_id,
        now_ms.saturating_add(TOKEN_TTL_MS),
    );
    // A role adds no authorizations. When a role declares its desired capabilities, use that
    // declaration only to restrict explicitly granted capabilities.
    let additions = request.granted_caps.iter().copied().filter(|capability| {
        principal.is_human()
            || principal
                .proc_claims()
                .is_some_and(|actor| actor.capabilities.contains(capability))
    });
    claims.attenuate(record, additions);
    launch
        .env
        .insert("OCTOII_SOCK".into(), socket.as_os_str().to_owned());
    launch.env.insert(
        "OCTOII_TOKEN".into(),
        token
            .encode_env()
            .with(|value| OsString::from(value.as_str())),
    );
    let skill = request.skill_prompt.assemble(&record.budget);
    let role_prompt = request
        .resolved_role
        .as_ref()
        .map(|role| role.prompt.as_str());
    let prompt = [
        skill.as_deref(),
        role_prompt.filter(|prompt| !prompt.is_empty()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n");
    if !prompt.is_empty() {
        launch
            .env
            .insert("OCTOII_SKILL_PROMPT".into(), prompt.into());
    }
    Ok(Some(ProcCredentialRecord {
        digest: digest(&token),
        claims,
    }))
}

fn authenticated_claims(claims: &ProcClaims, now: u64) -> Result<CallerPrincipal> {
    if claims.expires_ms <= now {
        return Err(GateError::Expired.into());
    }
    Ok(CallerPrincipal::from_proc_claims(claims.clone()))
}

fn digest(token: &ProcToken) -> [u8; 32] {
    token.with_secret(|bytes| blake3::derive_key("octoii/v1/proc-token/bearer", bytes))
}

fn host_secret(
    key: CredentialKey<'_>,
    credentials: &dyn CredentialStore,
) -> Result<HolderAuthToken> {
    match key.load_32(credentials) {
        Ok(secret) => Ok(HolderAuthToken::from_bytes(secret)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let secret = HolderAuthToken::generate().map_err(host_error)?;
            let secret = octoii_core::secrets::Redacted::new(secret.as_bytes().to_vec());
            credentials.store(key, &secret).map_err(host_error)?;
            key.load_32(credentials)
                .map(HolderAuthToken::from_bytes)
                .map_err(host_error)
        }
        Err(error) => Err(host_error(error)),
    }
}

fn launch_failure(error: &LaunchError) -> ProcState {
    let io = match error {
        LaunchError::Terminal(TermError::Io(error)) | LaunchError::Io(error) => Some(error),
        _ => None,
    };
    if io.is_some_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        )
    }) {
        ProcState::Lost
    } else {
        ProcState::Unknown
    }
}

fn term_key(key: TerminalKey) -> KeyInput {
    match key {
        TerminalKey::Bytes(bytes) => KeyInput::Bytes(bytes),
        TerminalKey::Enter => KeyInput::Enter,
        TerminalKey::Escape => KeyInput::Escape,
        TerminalKey::Backspace => KeyInput::Backspace,
    }
}

#[cfg(all(test, feature = "harnesses"))]
mod tests;
