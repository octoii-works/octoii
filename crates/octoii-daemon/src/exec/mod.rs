use crate::error::DaemonError;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    ops::Deref,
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
    store::{
        LocalBinding, PendingDispatch, ProcCredentialRecord, StateStore, StoreActor, host_error,
    },
};
mod local_state;
pub(crate) use local_state::LocalProcState;
mod approval_commands;
mod bearers;
use bearers::{Bearers, Lookup as BearerLookup, PendingBearerRegistration};
mod artifacts;
pub(crate) use artifacts::FETCH_TAG;
mod attachments;
mod automation;
mod browser_auth;
mod browser_evidence;
pub(crate) mod browser_port;
pub(crate) mod command_dispatch;
pub(crate) mod drivers;
mod handles;
mod health;
pub(crate) mod host_browser;
mod host_catalog;
pub(crate) mod host_chrome;
mod host_chrome_cleanup;
mod idle;
mod maintenance;
mod memory;
mod operations;
pub(crate) mod peer_management;
mod pty_snapshots;
mod recovery;
mod run;
#[cfg(test)]
mod runtime_regressions;
mod schedule;
mod settings;
mod slots;
mod spawn;
mod state;
mod terminal_activity;
#[cfg(test)]
pub(crate) mod test_hub;
mod upgrade;
pub(crate) use upgrade::RELEASE_TAG;
mod wake;
use drivers::{profiles, pty, remote_receiver, terminal};

use {
    self::drivers::StructuredProc,
    octoii_core::{NoticeKind, SendReceipt},
};

type Result<T> = std::result::Result<T, DaemonError>;
mod delivery;
mod dispatch;
mod exec_exits;
#[cfg(test)]
mod exec_golden;
mod relocate_workspace;
#[cfg(test)]
mod remote_terminal_golden;
pub(crate) mod tool_gateway;
mod window_blocks;
mod window_scenes;
use tool_gateway::ToolGateway;
const TOKEN_TTL_MS: u64 = 60 * 60 * 1000;
const BEARER_ACTIVATION_MS: u64 = 15_000;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(8);

pub(crate) struct ProcManager {
    kernel: crate::kernel_auth::KernelAuth,
    bearers: Bearers,
    store: StoreActor,
    state: ExecContext,
    active_local_procs: Arc<AtomicUsize>,
    pub(crate) browsers: crate::browser::BrowserService,
    pub(crate) display: crate::display::DisplayPort,
    clock: HostClock,
    host_secret: HolderAuthToken,
    operator_signer: ed25519_dalek::SigningKey,
    peers: peer_management::PeerManager,
    socket: PathBuf,
    active_terminal: watch::Sender<Option<ActiveTerminal>>,
    release_restart: watch::Sender<()>,
    release_install: Mutex<()>,
    exec_endpoint: Option<crate::peer_mesh::transport::ExecEndpoint>,
    started_ms: u64,
}

pub(crate) struct ApprovalDispatchGate {
    scope: DispatchScope,
    store: StoreActor,
    dispatch: PendingDispatch,
}

struct DispatchScope {
    kernel: crate::kernel_auth::KernelAuth,
    health: crate::kernel_auth::health::SessionHealthTable,
    workspace_fence: crate::kernel_auth::WorkspaceFence,
    session: SessionId,
    instance: ProcInstance,
    generation: u64,
}

impl ApprovalDispatchGate {
    pub(crate) async fn verify(mut self) -> Result<()> {
        self.scope.verify().await?;
        self.store.check_dispatch_start(&mut self.dispatch).await?;
        self.scope.verify().await
    }
}

impl DispatchScope {
    async fn verify(&self) -> Result<()> {
        self.health.check(self.session)?;
        if self.kernel.publication_pending(self.session) {
            return Err(GateError::Expired.into());
        }
        let workspace = self
            .kernel
            .inspect(|kernel| {
                let record = kernel.proc(self.instance).ok()?;
                if record.session_id != self.session
                    || record.state != ProcState::Running
                    || kernel.is_stopping(self.instance)
                    || kernel.policy(self.instance).ok()?.checkout_generation != self.generation
                {
                    return None;
                }
                kernel
                    .session(self.session)
                    .and_then(|row| kernel.workspace(row.workspace))
                    .cloned()
            })
            .ok_or(GateError::Expired)?;
        if workspace.generation != self.generation
            || self.workspace_fence.current() == Some(workspace.id)
        {
            return Err(GateError::Expired.into());
        }
        let identity = workspace.identity;
        let root = workspace.root.clone();
        let current = tokio::task::spawn_blocking(move || {
            crate::platform::workspace::workspace_identity(&root)
        })
        .await
        .map_err(host_error)?
        .map_err(host_error)?;
        if current != identity || self.kernel.workspace(workspace.id).as_ref() != Some(&workspace) {
            return Err(GateError::Expired.into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ActiveTerminal {
    pub(crate) owner: ProcInstance,
    viewer: ViewerId,
    generation: u64,
}

#[derive(Clone)]
struct ExecContext(Rc<ExecFields>);

impl Deref for ExecContext {
    type Target = ExecFields;

    fn deref(&self) -> &ExecFields {
        &self.0
    }
}

#[cfg(test)]
type ScheduledVmPause = (tokio::sync::oneshot::Sender<()>, Duration);

struct ExecFields {
    kernel: crate::kernel_auth::KernelAuth,
    tool_commands: slots::Value<Option<command_dispatch::CommandSender>>,
    browser_cleanup_at_ms: Rc<std::cell::Cell<u64>>,
    host_directory: slots::Value<crate::peer_mesh::transport::HostDirectory>,
    mesh_endpoint: slots::Value<Option<crate::peer_mesh::transport::ExecEndpoint>>,
    peer_grants: crate::peer_mesh::transport::grants::ExecPeerGrants,
    profile_root: PathBuf,
    automation: crate::automation::AutomationService,
    #[cfg(test)]
    schedule_vm_delay: Rc<std::cell::RefCell<Option<ScheduledVmPause>>>,
    active_schedules: Rc<
        std::cell::RefCell<
            std::collections::BTreeSet<(SessionId, octoii_core::schedule::ScheduleId)>,
        >,
    >,
    models: Option<(Arc<Models>, String)>,
    store: StoreActor,
    pty: Rc<Mutex<pty::PtyDriver>>,
    executions: handles::ExecutionTable,
    terminal_activity: terminal_activity::ActivityHub,
    index: EntryIndex,
    delivery: delivery::DeliveryPoll,
    exec_receivers: remote_receiver::ExecReceivers,
    exec_exits: Rc<Mutex<exec_exits::ExecExits>>,
    receiver_workspaces: remote_receiver::ReceiverWorkspaces,
    tool_socket: PathBuf,
    clock: HostClock,

    worktrees: crate::worktree::WorktreeService,
    idle_since: slots::Map<ProcInstance, u64>,
    entry_sources: EventHub,
    bearers: Bearers,
    viewers: slots::Map<(ProcInstance, u64), ViewerGrant>,
    remote_terminals:
        slots::Map<(ProcInstance, u64), Weak<drivers::remote_terminal::RemoteTerminal>>,
    next_viewer: Rc<std::cell::Cell<u64>>,
    active_local_procs: Arc<AtomicUsize>,
    session_health: crate::kernel_auth::health::SessionHealthTable,
    workspace_pending: crate::kernel_auth::WorkspaceFence,
    local_stops: slots::Set<ProcInstance>,
    local_outcomes: slots::Map<ProcInstance, health::LocalOutcome>,
    interrupted: slots::Set<ProcInstance>,
    changes: broadcast::Sender<ProcRecord>,
}

#[derive(Clone)]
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
        let store = StoreActor::open(profile).await?;
        Self::open_with_store(profile, socket, models, store).await
    }

    async fn open_with_store(
        profile: &crate::LocalProfile,
        socket: PathBuf,
        models: Option<(Arc<Models>, String)>,
        store: StoreActor,
    ) -> Result<Self> {
        let directory = profile.directory().canonicalize().map_err(host_error)?;
        let host = profile.host_id();
        let kernel = crate::kernel_auth::KernelAuth::new(store.load_kernel(host).await?);
        let host_directory = crate::peer_mesh::transport::HostDirectory::default();
        host_directory
            .replace(store.host_contacts().await?)
            .map_err(host_error)?;
        let credentials = profile.credential_store();
        let pty = pty::PtyDriver::new(&directory, credentials.clone()).map_err(host_error)?;
        let worktrees = crate::worktree::WorktreeService::open(&directory).map_err(host_error)?;
        let approved = store.approved_config().await?;
        let automation =
            crate::automation::AutomationService::start(octoii_protocol::config::ConfigSnapshot {
                approved: approved.as_ref().map(Into::into),
            })
            .map_err(host_error)?;
        let browser_workers = automation.workers.clone();
        let exec_exits =
            exec_exits::ExecExits::open(&directory, profile.device_signer()).map_err(host_error)?;
        let clock = profile.clock();
        let active_local_procs = Arc::new(AtomicUsize::new(0));
        let bearers = Bearers::default();
        let state = ExecContext(Rc::new(ExecFields {
            kernel: kernel.clone(),
            tool_commands: Default::default(),
            browser_cleanup_at_ms: Default::default(),
            profile_root: directory.clone(),
            automation,
            #[cfg(test)]
            schedule_vm_delay: Default::default(),
            active_schedules: Default::default(),
            host_directory: slots::Value::new(host_directory),
            mesh_endpoint: Default::default(),
            peer_grants: crate::peer_mesh::transport::grants::ExecPeerGrants::new(profile),
            models,
            store: store.clone(),
            pty: Rc::new(Mutex::new(pty)),
            executions: handles::ExecutionTable::default(),
            terminal_activity: terminal_activity::ActivityHub::default(),
            index: EntryIndex::default(),
            delivery: delivery::DeliveryPoll::default(),
            exec_receivers: remote_receiver::ExecReceivers::default(),
            exec_exits: Rc::new(Mutex::new(exec_exits)),
            receiver_workspaces: Default::default(),
            tool_socket: socket.clone(),
            clock: clock.clone(),

            worktrees,
            idle_since: Default::default(),
            entry_sources: EventHub::default(),
            bearers: bearers.clone(),
            viewers: Default::default(),
            remote_terminals: Default::default(),
            next_viewer: Rc::new(std::cell::Cell::new(1)),
            active_local_procs: active_local_procs.clone(),
            session_health: crate::kernel_auth::health::SessionHealthTable::new(
                profile.device_id().to_ed25519_bytes(),
            ),
            workspace_pending: Default::default(),
            local_stops: Default::default(),
            local_outcomes: Default::default(),
            interrupted: Default::default(),
            changes: broadcast::channel(256).0,
        }));
        {
            let mut state = ExecContext::clone(&state);
            state.recover(clock.now_ms()).await?;
            state.update_active_local_procs();
        }
        Ok(Self {
            kernel,
            bearers,
            store,
            state,
            active_local_procs,
            browsers: crate::browser::BrowserService::new(
                clock.clone(),
                Default::default(),
                browser_workers,
            ),
            display: crate::display::DisplayPort::new(clock.clone()),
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

    pub(crate) fn exec_endpoint(&self) -> Option<&crate::peer_mesh::transport::ExecEndpoint> {
        self.exec_endpoint.as_ref()
    }

    async fn tool_gateway(&self, principal: CallerPrincipal) -> ToolGateway {
        let (commands, workers) = {
            let state = self.state.clone();
            (state.tool_commands.get(), state.automation.workers.clone())
        };
        ToolGateway::new(commands, principal, self.clock.clone(), workers)
    }

    pub(crate) async fn shutdown_store(&self) -> Result<()> {
        self.store.shutdown().await
    }

    pub(crate) fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) async fn principal(&self, mut credential: RpcCredential) -> Result<CallerPrincipal> {
        match &mut credential {
            RpcCredential::Host(bytes) => {
                #[cfg(target_os = "macos")]
                let candidate = crate::host_client_digest(
                    octoii_runtime::profile::keychain::ClientKind::Cli,
                    bytes,
                );
                #[cfg(target_os = "linux")]
                let candidate = *bytes;
                zeroize::Zeroize::zeroize(bytes);
                if self
                    .host_secret
                    .matches(&HolderAuthToken::from_bytes(candidate))
                {
                    Ok(CallerPrincipal::human_root())
                } else {
                    Err(DaemonError::Unauthorized)
                }
            }
            RpcCredential::Window(_) => Err(DaemonError::Unauthorized),
            RpcCredential::Proc(token) => {
                let digest = digest(token);
                let now = self.now();
                let (activation, mut ready) = match self.bearers.lookup(&digest, now)? {
                    BearerLookup::Active(claims) => return authenticated_claims(&claims, now),
                    BearerLookup::Pending(activation, ready) => (activation, ready),
                };
                // Gate authority starts only after the exact Running record is durable.
                let notified = tokio::select! {
                    _ = self.clock.sleep_until(activation.deadline_ms) => None,
                    result = ready.changed() => Some(result),
                };
                let now = self.now();
                if now >= activation.deadline_ms {
                    self.bearers.expire(now);
                    return Err(GateError::Expired.into());
                }
                notified
                    .ok_or(GateError::Expired)?
                    .map_err(|_| DaemonError::Unauthorized)?;
                let now = self.now();
                if now >= activation.deadline_ms {
                    return Err(GateError::Expired.into());
                }
                let claims = self
                    .bearers
                    .get(&digest)
                    .filter(|claims| *claims == activation.claims)
                    .ok_or(DaemonError::Unauthorized)?;
                authenticated_claims(&claims, now)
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
            .clone()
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
        let hub = {
            let state = self.state.clone();
            let record = state.agent_proc(principal, target, self.now())?;
            if !record.driver.has_entries() {
                return Err(GateError::Unsupported("Proc has no structured entries".into()).into());
            }
            state.entry_sources.clone()
        };
        Ok(hub.subscribe(principal.clone(), target, after))
    }

    pub(crate) async fn check_entries(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
    ) -> Result<bool> {
        let state = self.state.clone();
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
        let state = self.state.clone();
        let record = state.agent_proc(principal, target, self.now())?;
        let page = state.store.entries(&record, after).await?;
        Ok((page, record.state.is_terminal()))
    }

    pub(crate) async fn window_model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
        active_window: watch::Receiver<()>,
    ) -> Result<Option<ModelInfo>> {
        let state = self.state.clone();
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
        if selection.is_some() {
            state.ensure_writer()?;
            state.checkout_generation(record.session_id)?;
        }
        let model = state
            .executions
            .driver(target, |session| match (&selection, session) {
                (Some(_), Some(StructuredProc::Idle(session)))
                    if record.state == ProcState::Idle && !session.is_closed() =>
                {
                    session.model.clone()
                }
                (None, Some(StructuredProc::Idle(session))) => session.model.clone(),
                (None, Some(StructuredProc::Running { model, .. })) => model.clone(),
                _ => None,
            });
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
        let state = self.state.clone();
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
        if state.kernel.is_stopping(target) {
            return Err(GateError::InvalidTransition.into());
        }
        let cancel = state
            .executions
            .driver(target, |driver| match driver {
                Some(StructuredProc::Running {
                    task,
                    dispatch: active,
                    cancel,
                    ..
                }) if active.id == dispatch && !task.is_finished() => cancel.clone(),
                _ => None,
            })
            .ok_or(GateError::InvalidTransition)?;
        cancel
            .send(true)
            .map_err(|_| GateError::InvalidTransition)?;
        Ok(SyscallReply::Ack)
    }

    async fn target(
        &self,
        principal: &CallerPrincipal,
        target: &ProcRef,
        operation: fn(ProcInstance) -> Operation,
    ) -> Result<(ProcInstance, TermHandle)> {
        let state = self.state.clone();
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
        let state = self.state.clone();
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
        resolve: impl FnOnce(&ExecContext, fn(ProcInstance) -> Operation) -> Result<ProcInstance>,
    ) -> Result<Attached> {
        let (instance, viewer, operation, handle) = {
            let state = self.state.clone();
            let authorize = match role {
                ViewerRole::Observer => Operation::ReadProc,
                ViewerRole::Controller => Operation::ControlProc,
            };
            let instance = resolve(&state, authorize)?;
            let viewer = ViewerId(state.next_viewer.get());
            state.next_viewer.set(
                viewer
                    .0
                    .checked_add(1)
                    .ok_or_else(|| GateError::InvalidRequest("viewer identity exhausted".into()))?,
            );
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
            let state = self.state.clone();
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
        let state = self.state.clone();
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
            let state = self.state.clone();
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
            WindowError::Store(octoii_wire::wire_storage::storage_error(error))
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

#[cfg(target_os = "macos")]
fn host_secret(
    key: CredentialKey<'_>,
    credentials: &dyn CredentialStore,
) -> Result<HolderAuthToken> {
    key.load_32(credentials)
        .map(HolderAuthToken::from_bytes)
        .map_err(host_error)
}

#[cfg(target_os = "linux")]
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
