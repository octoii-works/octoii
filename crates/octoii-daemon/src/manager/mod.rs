use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

use octoii_ai::models::Models;
use octoii_client::rpc::WindowError;
use octoii_client::rpc::{ModelChoice, ModelInfo, ModelSelection, RpcCredential, RpcError};
use octoii_core::{
    AccountSource, AgentProfile, CallerPrincipal, Cascade, DeliveryMode, DriverAdmission,
    DriverKind, EntryPage, ExecutorEntrance, ForkDestination, GateError, Kernel, KernelSnapshot,
    LocalProcState, Operation, ProcClaims, ProcDriver, ProcHost, ProcId, ProcInstance, ProcKind,
    ProcRecord, ProcRef, ProcState, ProcToken, PtySize, ScheduleRequest, SessionId, SessionRecord,
    SpawnRequest, Syscall, SyscallReply, TerminalKey, TerminalSurface, ViewerId, ViewerRole,
    WorkspaceId, WorkspaceRegistration,
};
use octoii_runtime::{
    BuiltinModel, HostClock,
    profile::{CredentialKey, load_credential, persist_credential},
};
use octoii_term::{
    ControlPrincipal, HolderAuthToken, InjectorPrincipal, KeyInput, LaunchError, TermError,
    TermHandle, TermId, TermManager, TermState, TerminalAttachment as PtyAttachment,
};
use std::sync::Arc;
use tokio::{
    sync::{Mutex, watch},
    time::sleep,
};

use crate::{
    hub::{
        entry_stream::{EntryTail, EventHub},
        search::EntryIndex,
    },
    state::{LocalBinding, PendingDispatch, ProcCredentialRecord, StateStore, host_error},
};
pub(crate) mod drivers;
mod pty_snapshots;
mod state;
mod terminal_activity;
#[cfg(test)]
mod test_hub;
use drivers::{profiles, pty, remote_receiver, terminal};

use {
    self::drivers::StructuredProc,
    octoii_core::{NoticeKind, SendReceipt},
};

type Result<T> = std::result::Result<T, RpcError>;
#[path = "delivery.rs"]
mod delivery;
#[path = "exec_exits.rs"]
mod exec_exits;
#[cfg(test)]
#[path = "exec_golden.rs"]
mod exec_golden;
#[path = "../state/relocate_workspace.rs"]
mod relocate_workspace;
#[path = "../rpc/tool_gateway.rs"]
pub(crate) mod tool_gateway;
#[path = "../rpc/window_blocks.rs"]
mod window_blocks;
#[path = "../rpc/window_previews.rs"]
mod window_previews;
#[path = "../rpc/window_scenes.rs"]
mod window_scenes;
use tool_gateway::ToolGateway;
const TOKEN_TTL_MS: u64 = 60 * 60 * 1000;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(100);

pub(crate) struct ProcManager {
    state: Rc<Mutex<State>>,
    clock: HostClock,
    host_secret: HolderAuthToken,
    socket: PathBuf,
    active_terminal: watch::Sender<Option<ActiveTerminal>>,
    exec_endpoint: Option<crate::exec_peer::ExecEndpoint>,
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
        state.ensure_writer()?;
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
    profile_root: PathBuf,
    models: Option<(Arc<Models>, String)>,
    store: StateStore,
    pty: pty::PtyDriver,
    terms: BTreeMap<ProcInstance, HeldTerminal>,
    terminal_activity: terminal_activity::ActivityHub,
    index: EntryIndex,
    delivery: delivery::DeliveryPoll,
    exec_receivers: remote_receiver::ExecReceivers,
    exec_exits: exec_exits::ExecExits,
    tool_state: Weak<Mutex<State>>,
    tool_socket: PathBuf,
    clock: HostClock,

    structured: BTreeMap<ProcInstance, StructuredProc>,
    entry_sources: EventHub,
    bearers: BTreeMap<[u8; 32], ProcClaims>,
    viewers: BTreeMap<(ProcInstance, u64), ViewerGrant>,
    next_viewer: u64,
    read_only: bool,
}

struct HeldTerminal {
    handle: TermHandle,
    binding: LocalProcState,
    pgid: i32,
    credential: Option<ProcCredentialRecord>,
    checkpoint_position: Option<(u64, u64)>,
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
        let pty = pty::PtyDriver::new(&directory).map_err(host_error)?;
        let exec_exits = exec_exits::ExecExits::open(&directory, profile.exec_device_signer())
            .map_err(host_error)?;
        let clock = profile.clock();
        let state = Rc::new_cyclic(|weak| {
            Mutex::new(State {
                kernel,
                profile_root: directory.clone(),
                models,
                store,
                pty,
                terms: BTreeMap::new(),
                terminal_activity: terminal_activity::ActivityHub::default(),
                index: EntryIndex::default(),
                delivery: delivery::DeliveryPoll::default(),
                exec_receivers: remote_receiver::ExecReceivers::default(),
                exec_exits,
                tool_state: weak.clone(),
                tool_socket: socket.clone(),
                clock,

                structured: BTreeMap::new(),
                entry_sources: EventHub::default(),
                bearers: BTreeMap::new(),
                viewers: BTreeMap::new(),
                next_viewer: 1,
                read_only: false,
            })
        });
        state.lock().await.recover(clock.now_ms()).await?;
        Ok(Self {
            state,
            clock,
            host_secret: host_secret(&directory)?,
            socket,
            active_terminal: watch::channel(None).0,
            exec_endpoint: None,
        })
    }

    pub(crate) fn install_exec_endpoint(&mut self, endpoint: crate::exec_peer::ExecEndpoint) {
        self.exec_endpoint = Some(endpoint);
    }

    pub(crate) fn exec_endpoint(&self) -> Option<&crate::exec_peer::ExecEndpoint> {
        self.exec_endpoint.as_ref()
    }

    fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) async fn principal(&self, credential: RpcCredential) -> Result<CallerPrincipal> {
        match credential {
            RpcCredential::Host(bytes)
                if self
                    .host_secret
                    .matches(&HolderAuthToken::from_bytes(bytes)) =>
            {
                Ok(CallerPrincipal::human_root())
            }
            RpcCredential::Host(_) | RpcCredential::Window(_) => Err(RpcError::Unauthorized),
            RpcCredential::Proc(token) => {
                let state = self.state.lock().await;
                let claims = state
                    .bearers
                    .get(&digest(&token))
                    .ok_or(RpcError::Unauthorized)?;
                if claims.expires_ms <= self.now() {
                    return Err(GateError::Expired.into());
                }
                Ok(CallerPrincipal::from_proc_claims(claims.clone()))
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
            return Err(RpcError::Unauthorized);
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
            .map(|choice| ModelChoice {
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

    pub(crate) async fn call(
        &self,
        principal: &CallerPrincipal,
        syscall: Syscall,
    ) -> Result<SyscallReply> {
        match syscall {
            Syscall::SpawnRemote {
                session,
                executor,
                checkout,
                command,
            } => {
                self.spawn_remote_command(principal, session, executor, checkout, command)
                    .await
            }
            Syscall::RefreshRemote { target } => {
                self.refresh_remote_command(principal, target).await
            }
            Syscall::ExecuteProc { code } => {
                let gateway = ToolGateway {
                    state: Rc::downgrade(&self.state),
                    principal: principal.clone(),
                    socket: self.socket.clone(),
                    clock: self.clock,
                };
                let json = gateway.execute(&code).await?.to_string();
                Ok(SyscallReply::ToolValue { json })
            }
            Syscall::Wait { target } => self.wait(principal, &target).await,
            Syscall::Read {
                target,
                history_lines,
            } => self.screen(principal, &target, history_lines).await,
            Syscall::Send { target, text, mode } => {
                self.send(principal, &text, mode, |state, now| {
                    state.resolve(principal, &target, Operation::SendProc, now)
                })
                .await
            }
            Syscall::SendExact { target, text } => {
                self.send(principal, &text, DeliveryMode::Queue, |state, now| {
                    state.authorize_composer(principal, target, Operation::SendProc, now)?;
                    if text.trim().is_empty() {
                        return Err(
                            GateError::InvalidRequest("composer input is empty".into()).into()
                        );
                    }
                    Ok(target)
                })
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
                self.detach(principal, target, viewer, attachment_gen)
                    .await?;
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
                let mut state = self.state.lock().await;
                state
                    .call(principal, syscall, &self.socket, self.now())
                    .await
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
        state.viewer(principal, target, viewer, generation)?;
        state.handle(target)
    }

    async fn send(
        &self,
        principal: &CallerPrincipal,
        text: &str,
        mode: DeliveryMode,
        resolve: impl FnOnce(&State, u64) -> Result<ProcInstance>,
    ) -> Result<SyscallReply> {
        let handle = {
            let mut state = self.state.lock().await;
            let now = self.now();
            let instance = resolve(&state, now)?;

            if matches!(
                state.kernel.proc(instance)?.driver,
                DriverKind::Acp { .. } | DriverKind::Direct { .. } | DriverKind::Builtin
            ) {
                if !principal.is_human() {
                    return Err(GateError::Unauthorized.into());
                }
                if mode == DeliveryMode::Steer {
                    return Err(GateError::Unsupported("structured input steering".into()).into());
                }
                state.refresh(instance, now).await?;
                state.start_structured_run(instance, text, now).await?;
                return Ok(SyscallReply::Sent(SendReceipt::Queued));
            }
            state.handle(instance)?
        };
        if mode == DeliveryMode::Steer {
            return Err(GateError::Unsupported("native Pty steering".into()).into());
        }
        Ok(SyscallReply::Sent(deliver(&handle, text).await?))
    }

    async fn screen(
        &self,
        principal: &CallerPrincipal,
        target: &ProcRef,
        history_lines: usize,
    ) -> Result<SyscallReply> {
        let state = self.state.lock().await;
        let instance = state.resolve(principal, target, Operation::ReadProc, self.now())?;
        Ok(SyscallReply::Screen(
            terminal::PtyTerminal(&state.handle(instance)?).read_screen(history_lines.min(512)),
        ))
    }

    async fn wait(&self, principal: &CallerPrincipal, target: &ProcRef) -> Result<SyscallReply> {
        let instance =
            self.state
                .lock()
                .await
                .resolve(principal, target, Operation::ReadProc, self.now())?;
        loop {
            let result = {
                let mut state = self.state.lock().await;
                state
                    .kernel
                    .authorize(principal, Operation::ReadProc(instance), self.now())?;
                state.refresh(instance, self.now()).await?;
                let record = state.kernel.proc(instance)?;
                (record.state.is_terminal() || record.state == ProcState::Unknown)
                    .then(|| record.clone())
            };
            if let Some(record) = result {
                return Ok(SyscallReply::Process(record));
            }
            sleep(POLL).await;
        }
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
                .map_err(RpcError::Gate)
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
        let mut state = self.state.lock().await;
        let now_ms = self.now();
        let ids = state.terms.keys().copied();

        let ids = ids.chain(state.structured.keys().copied());
        let ids: Vec<_> = ids.collect();
        let mut checkpoints = Vec::new();
        for instance in ids {
            if let Err(error) = state.refresh(instance, now_ms).await {
                tracing::warn!(%error, "failed to reconcile native Proc");
                break;
            }
            if let Some(terminal) = state.terms.get(&instance) {
                let position = terminal.checkpoint_position();
                if terminal.checkpoint_position != Some(position) {
                    checkpoints.push((
                        position,
                        state.store.binding_path(instance.proc_id),
                        terminal.handle.clone(),
                        terminal.binding_record(),
                    ));
                }
            }
        }
        drop(state);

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
        let mut state = self.state.lock().await;
        state.poll_deliveries(now_ms).await;
        state.exec_receivers.refresh();
        let State {
            exec_exits, store, ..
        } = &mut *state;
        exec_exits.reconcile(store, now_ms).await;
        state.bearers.retain(|_, claims| claims.expires_ms > now_ms);
        if let Err(error) = state.refresh_index().await {
            tracing::debug!(%error, "entry index could not advance");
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

pub(crate) fn window_error(error: RpcError) -> WindowError {
    match error {
        RpcError::Unauthorized => WindowError::Unauthorized,
        RpcError::UnsupportedProtocol => WindowError::Host {
            message: error.to_string(),
        },
        RpcError::Window(error) => error,
        RpcError::Gate(error) => WindowError::Gate(error),
        RpcError::Store(error) => WindowError::Store(error),
        RpcError::Host { message } => WindowError::Host { message },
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
    offered: Option<AgentProfile>,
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
        offered
            .as_ref()
            .is_none_or(|profile| profile.requested_caps.contains(capability))
            && (principal.is_human()
                || principal
                    .proc_claims()
                    .is_some_and(|actor| actor.capabilities.contains(capability)))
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
    if let Some(prompt) = request.skill_prompt.assemble(record.depth()) {
        launch
            .env
            .insert("OCTOII_SKILL_PROMPT".into(), prompt.into());
    }
    Ok(Some(ProcCredentialRecord {
        digest: digest(&token),
        claims,
    }))
}

fn digest(token: &ProcToken) -> [u8; 32] {
    token.with_secret(|bytes| blake3::derive_key("octoii/v1/proc-token/bearer", bytes))
}

fn host_secret(directory: &Path) -> Result<HolderAuthToken> {
    match load_credential(directory, CredentialKey::Host) {
        Ok(secret) => Ok(HolderAuthToken::from_bytes(secret)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let secret = HolderAuthToken::generate().map_err(host_error)?;
            persist_credential(directory, CredentialKey::Host, secret.as_bytes())
                .map_err(host_error)?;
            Ok(HolderAuthToken::from_bytes(
                load_credential(directory, CredentialKey::Host).map_err(host_error)?,
            ))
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
