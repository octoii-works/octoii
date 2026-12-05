use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

use octoii_ai::models::Models;
use octoii_client::proc_os::{
    CredentialKey, ProcCredential, ProcRpcError, load_credential, persist_credential,
};
use octoii_client::ui_os::UiError;
use octoii_core::proc_kernel::{
    AccountSource, AgentProfile, CallerPrincipal, Cascade, DeliveryMode, DriverAdmission,
    DriverKind, ExecutorEntrance, ForkDestination, GateError, HostId, Kernel, KernelSnapshot,
    LocalProcState, Operation, ProcClaims, ProcHost, ProcId, ProcInstance, ProcKind, ProcRecord,
    ProcRef, ProcState, ProcToken, PtySize, ScheduleRequest, SessionId, SessionRecord,
    SpawnRequest, Syscall, SyscallReply, TerminalKey, TranscriptPage, ViewerId, ViewerRole,
    WorkspaceId, WorkspaceRegistration,
};
use octoii_runtime::HostClock;
use octoii_term::{
    ControlPrincipal, HolderAuthToken, InjectorPrincipal, KeyInput, LaunchError, TermError,
    TermHandle, TermId, TermManager, TermState, TerminalAttachment as PtyAttachment,
};
use std::sync::Arc;
use tokio::{
    sync::{Mutex, watch},
    time::sleep,
};

use super::{
    pty, pty_snapshots,
    search::TranscriptIndex,
    store::{LocalBinding, PendingDispatch, ProcCredentialRecord, ProcStore, host_error},
    terminal,
    transcript::{Sources, TranscriptTail},
};

use {
    super::structured::{self, StructuredProc},
    octoii_core::proc_kernel::{NoticeKind, SendReceipt},
};

type Result<T> = std::result::Result<T, ProcRpcError>;
#[path = "delivery.rs"]
mod delivery;
#[path = "display_blocks.rs"]
mod display_blocks;
#[path = "display_previews.rs"]
mod display_previews;
#[path = "display_scenes.rs"]
mod display_scenes;
#[path = "exec_exits.rs"]
mod exec_exits;
#[cfg(test)]
#[path = "exec_golden.rs"]
mod exec_golden;
#[path = "exec_origin.rs"]
mod exec_origin;
#[path = "exec_receiver.rs"]
mod exec_receiver;
#[path = "relocate_workspace.rs"]
mod relocate_workspace;
#[path = "tool_gateway.rs"]
pub(super) mod tool_gateway;
use tool_gateway::ToolGateway;
const TOKEN_TTL_MS: u64 = 60 * 60 * 1000;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(100);

pub(super) struct Runtime {
    state: Rc<Mutex<State>>,
    clock: HostClock,
    host_secret: HolderAuthToken,
    socket: PathBuf,
    active_terminal: watch::Sender<Option<ActiveTerminal>>,
    exec_endpoint: Option<crate::exec_peer::ExecEndpoint>,
}

pub(super) struct ApprovalDispatchGate {
    state: Weak<Mutex<State>>,
    session: SessionId,
    instance: ProcInstance,
    generation: u64,
    dispatch: PendingDispatch,
}

impl ApprovalDispatchGate {
    pub(super) async fn verify(mut self) -> Result<()> {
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
pub(super) struct ActiveTerminal {
    pub(super) owner: ProcInstance,
    viewer: ViewerId,
    generation: u64,
}

struct State {
    kernel: Kernel,
    profile_root: PathBuf,
    models: Option<(Arc<Models>, String)>,
    store: ProcStore,
    pty: pty::PtyDriver,
    terms: BTreeMap<ProcInstance, HeldTerminal>,
    index: TranscriptIndex,
    delivery: delivery::DeliveryPoll,
    exec_receivers: exec_receiver::ExecReceivers,
    exec_exits: exec_exits::ExecExits,
    tool_state: Weak<Mutex<State>>,
    tool_socket: PathBuf,
    clock: HostClock,

    structured: BTreeMap<ProcInstance, StructuredProc>,
    transcripts: Sources,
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

pub(super) enum Dispatch {
    Reply(SyscallReply),
    Attached(Attached),
    Transcript(TranscriptTail),
}

pub(super) struct Attached {
    pub(super) reply: octoii_core::proc_kernel::TerminalAttachment,
    pub(super) terminal: PtyAttachment,
    pub(super) handle: TermHandle,
    pub(super) principal: CallerPrincipal,
    pub(super) operation: Operation,
}

impl Runtime {
    pub(super) async fn open(
        profile: &crate::LocalProfile,
        socket: PathBuf,
        models: Option<(Arc<Models>, String)>,
    ) -> Result<Self> {
        let store = ProcStore::open(profile).await?;
        Self::open_with_store(profile, socket, models, store).await
    }

    async fn open_with_store(
        profile: &crate::LocalProfile,
        socket: PathBuf,
        models: Option<(Arc<Models>, String)>,
        store: ProcStore,
    ) -> Result<Self> {
        let directory = profile.directory().canonicalize().map_err(host_error)?;
        let host = HostId(profile.device_id().0);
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
                index: TranscriptIndex::default(),
                delivery: delivery::DeliveryPoll::default(),
                exec_receivers: exec_receiver::ExecReceivers::default(),
                exec_exits,
                tool_state: weak.clone(),
                tool_socket: socket.clone(),
                clock,

                structured: BTreeMap::new(),
                transcripts: Sources::default(),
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

    pub(super) fn install_exec_endpoint(&mut self, endpoint: crate::exec_peer::ExecEndpoint) {
        self.exec_endpoint = Some(endpoint);
    }

    pub(super) fn exec_endpoint(&self) -> Option<&crate::exec_peer::ExecEndpoint> {
        self.exec_endpoint.as_ref()
    }

    fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(super) async fn principal(&self, credential: ProcCredential) -> Result<CallerPrincipal> {
        match credential {
            ProcCredential::Host(bytes)
                if self
                    .host_secret
                    .matches(&HolderAuthToken::from_bytes(bytes)) =>
            {
                Ok(CallerPrincipal::human_root())
            }
            ProcCredential::Host(_) => Err(ProcRpcError::Unauthorized),
            ProcCredential::Proc(token) => {
                let state = self.state.lock().await;
                let claims = state
                    .bearers
                    .get(&digest(&token))
                    .ok_or(ProcRpcError::Unauthorized)?;
                if claims.expires_ms <= self.now() {
                    return Err(GateError::Expired.into());
                }
                Ok(CallerPrincipal::from_proc_claims(claims.clone()))
            }
        }
    }

    pub(super) fn active_terminal(&self) -> watch::Receiver<Option<ActiveTerminal>> {
        self.active_terminal.subscribe()
    }

    pub(super) async fn authorize_ui(
        &self,
        principal: &CallerPrincipal,
        operation: Operation,
    ) -> std::result::Result<(), UiError> {
        self.state
            .lock()
            .await
            .kernel
            .authorize(principal, operation, self.now())
            .map_err(UiError::Gate)
    }

    pub(super) async fn dispatch(
        &self,
        credential: ProcCredential,
        syscall: Syscall,
    ) -> Result<Dispatch> {
        let principal = self.principal(credential).await?;
        match syscall {
            Syscall::Attach { target, role } => self
                .attach(principal, &target, role)
                .await
                .map(Dispatch::Attached),
            Syscall::FollowTranscript { target, after } => self
                .open_transcript(&principal, target, after)
                .await
                .map(Dispatch::Transcript),
            syscall => self.call(&principal, syscall).await.map(Dispatch::Reply),
        }
    }

    pub(super) async fn open_transcript(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<TranscriptTail> {
        let mut state = self.state.lock().await;
        let record = state.transcript_proc(principal, target, self.now())?;
        if !record.driver.has_transcript() {
            return Err(
                GateError::Unsupported("this Proc has no structured transcript".into()).into(),
            );
        }
        Ok(state
            .transcripts
            .subscribe(principal.clone(), target, after))
    }

    pub(super) async fn check_transcript(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
    ) -> Result<bool> {
        let state = self.state.lock().await;
        Ok(state
            .transcript_proc(principal, target, self.now())?
            .state
            .is_terminal())
    }

    pub(super) async fn transcript_page(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<(TranscriptPage, bool)> {
        let state = self.state.lock().await;
        let record = state.transcript_proc(principal, target, self.now())?;
        let page = state.store.transcript(record, after).await?;
        Ok((page, record.state.is_terminal()))
    }

    pub(super) async fn call(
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
                self.send(principal, &target, &text, mode).await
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
        target: &ProcRef,
        text: &str,
        mode: DeliveryMode,
    ) -> Result<SyscallReply> {
        let handle = {
            let mut state = self.state.lock().await;
            let now = self.now();
            let instance = state.resolve(principal, target, Operation::SendProc, now)?;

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
        let screen = state.handle(instance)?.read_screen(history_lines.min(512));
        Ok(SyscallReply::Screen(terminal::screen(screen)))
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

    async fn attach(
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
            handle.attach(octoii_term::ViewerId(viewer.0), terminal::term_role(role)),
        )
        .await
        .map_err(host_error)?
        .map_err(host_error)?;
        let ready = {
            let mut state = self.state.lock().await;
            state
                .kernel
                .authorize(&principal, operation, self.now())
                .map_err(ProcRpcError::Gate)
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
            let _ = handle
                .detach(octoii_term::ViewerId(viewer.0), terminal.attachment_gen)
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
        let reply = octoii_core::proc_kernel::TerminalAttachment {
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

    pub(super) async fn can_stream(&self, attached: &Attached) -> bool {
        let state = self.state.lock().await;
        state
            .kernel
            .authorize(&attached.principal, attached.operation, self.now())
            .is_ok()
    }

    pub(super) async fn detach(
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
        let result = handle
            .detach(octoii_term::ViewerId(viewer.0), generation)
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

    pub(super) async fn tick(&self) {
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
                    match ProcStore::write_binding_at(&path, &binding) {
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
            tracing::debug!(%error, "transcript index could not advance");
        }
    }
}

async fn deliver(handle: &TermHandle, text: &str) -> Result<octoii_core::proc_kernel::SendReceipt> {
    let mode = octoii_term::DeliveryMode::PasteAndEnter {
        paste_gap: Duration::from_millis(80),
    };
    let receipt = handle
        .send_injected(InjectorPrincipal::authorized_by_host(), text, mode)
        .await
        .map_err(host_error)?;
    Ok(terminal::send_receipt(receipt))
}

pub(super) fn ui_error(error: ProcRpcError) -> UiError {
    match error {
        ProcRpcError::Unauthorized => UiError::Unauthorized,
        ProcRpcError::UnsupportedProtocol => UiError::UnsupportedProtocol,
        ProcRpcError::Gate(error) => UiError::Gate(error),
        ProcRpcError::Store(error) => UiError::Store(error),
        ProcRpcError::Host { message } => UiError::Host { message },
    }
}

impl State {
    fn transcript_proc(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        now_ms: u64,
    ) -> Result<&ProcRecord> {
        self.kernel
            .authorize(principal, Operation::ReadProc(target), now_ms)?;
        Ok(self.kernel.proc(target)?)
    }

    fn ensure_writer(&self) -> Result<()> {
        if self.read_only {
            Err(GateError::Persistence(
                "a partial local publication requires daemon recovery".into(),
            )
            .into())
        } else {
            Ok(())
        }
    }

    fn handle(&self, instance: ProcInstance) -> Result<TermHandle> {
        self.kernel.proc(instance)?;
        Ok(self
            .terms
            .get(&instance)
            .ok_or_else(|| GateError::Driver("this Proc has no live terminal binding".into()))?
            .handle
            .clone())
    }

    fn viewer(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        viewer: ViewerId,
        generation: u64,
    ) -> Result<()> {
        let matches = self
            .viewers
            .get(&(target, viewer.0))
            .is_some_and(|grant| grant.generation == generation && grant.principal == *principal);
        if matches {
            Ok(())
        } else {
            Err(GateError::Unauthorized.into())
        }
    }

    fn resolve(
        &self,
        principal: &CallerPrincipal,
        target: &ProcRef,
        operation: fn(ProcInstance) -> Operation,
        now_ms: u64,
    ) -> Result<ProcInstance> {
        let resolved = match &target.host {
            Some(ProcHost::Name(name)) => crate::exec_peer::resolve_route(&self.profile_root, name)
                .map_err(|_| GateError::UnknownHost)
                .and_then(|host| self.kernel.resolve_at(host, &target.handle)),
            _ => self.kernel.resolve(target),
        };
        let record = resolved.map_err(|error| {
            if principal.is_human() {
                error
            } else {
                GateError::Unauthorized
            }
        })?;
        let instance = record.instance();
        let operation = operation(instance);
        self.kernel.authorize(principal, operation, now_ms)?;
        if record.host != self.kernel.host() && !matches!(operation, Operation::ReadProc(_)) {
            return Err(GateError::Unsupported(
                "remote control requires an exec connection".into(),
            )
            .into());
        }
        Ok(instance)
    }

    async fn call(
        &mut self,
        principal: &CallerPrincipal,
        syscall: Syscall,
        socket: &Path,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        match syscall {
            Syscall::WorkspaceRegister { path, id } => self.register(principal, &path, id, now_ms),
            Syscall::WorkspaceRelocate {
                workspace,
                destination,
            } => self.relocate_workspace(principal, workspace, destination, now_ms),
            Syscall::RequestMobileApproval {
                target,
                approver,
                text,
            } => {
                self.ensure_writer()?;
                if !principal.is_human() {
                    return Err(GateError::Unauthorized.into());
                }
                if text.is_empty() || text.len() > structured::MAX_PROMPT_BYTES {
                    return Err(GateError::InvalidRequest(
                        "approval input is empty or exceeds its budget".into(),
                    )
                    .into());
                }
                let instance = self.resolve(principal, &target, Operation::SendProc, now_ms)?;
                let session = self.delivery_target(instance)?;
                let record = self.kernel.proc(instance)?;
                let ticket = self
                    .store
                    .request_mobile_approval(
                        record,
                        approver,
                        self.checkout_generation(session)?,
                        text,
                    )
                    .await?;
                Ok(SyscallReply::MobileApproval(ticket))
            }
            Syscall::SessionCreate { workspace, title } => {
                self.create_session(principal, workspace, title, now_ms)
                    .await
            }
            Syscall::Spawn { session, spec } => {
                self.spawn(
                    principal,
                    Start::Existing(ExecutorEntrance::Spawn(session)),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::SpawnRemote { .. } | Syscall::RefreshRemote { .. } => {
                Err(GateError::Unauthorized.into())
            }
            Syscall::SpawnWithPtySnapshots { session, spec } => {
                self.spawn(
                    principal,
                    Start::SpawnWithPtySnapshots(session),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::PublishPtySnapshot { target } => {
                self.publish_pty_snapshot(principal, target, now_ms).await
            }
            Syscall::PtySnapshots { target, after } => {
                self.kernel
                    .authorize(principal, Operation::ReadProc(target), now_ms)?;
                let record = self.kernel.proc(target)?;
                Ok(SyscallReply::PtySnapshots(
                    self.store.pty_snapshots(record, after).await?,
                ))
            }
            Syscall::Kill { target, cascade } => {
                self.stop(principal, &target, cascade, now_ms).await
            }
            Syscall::Transcript { target, after } => {
                let instance = self.resolve(principal, &target, Operation::ReadProc, now_ms)?;
                let record = self.kernel.proc(instance)?;
                Ok(SyscallReply::Transcript(
                    self.store.transcript(record, after).await?,
                ))
            }
            Syscall::SearchTranscripts { query } => {
                self.search_transcripts(principal, &query, now_ms).await
            }
            Syscall::RewindBuiltin { target, checkpoint } => {
                self.ensure_writer()?;
                let instance =
                    self.resolve(principal, &target, Operation::ConfigureProc, now_ms)?;
                let record = self.kernel.proc(instance)?;
                if record.driver != DriverKind::Builtin || record.state != ProcState::Idle {
                    return Err(GateError::Unsupported(
                        "rewind requires an idle Builtin Proc".into(),
                    )
                    .into());
                }
                self.store.rewind_builtin(record, checkpoint).await?;
                Ok(SyscallReply::Ack)
            }
            Syscall::List { session } => {
                self.kernel
                    .authorize(principal, Operation::ListProcesses, now_ms)?;
                Ok(SyscallReply::Processes(
                    self.kernel
                        .processes()
                        .filter(|record| session.is_none_or(|session| session == record.session_id))
                        .filter(|record| {
                            self.kernel
                                .authorize(
                                    principal,
                                    Operation::ReadProc(record.instance()),
                                    now_ms,
                                )
                                .is_ok()
                        })
                        .cloned()
                        .collect(),
                ))
            }
            Syscall::Get { target } => {
                let instance = self.resolve(principal, &target, Operation::ReadProc, now_ms)?;
                self.refresh(instance, now_ms).await?;
                Ok(SyscallReply::Process(self.kernel.proc(instance)?.clone()))
            }
            Syscall::SessionList => {
                self.kernel
                    .authorize(principal, Operation::ListSessions, now_ms)?;
                Ok(SyscallReply::Sessions(
                    self.kernel
                        .sessions()
                        .filter(|row| {
                            self.kernel
                                .authorize(principal, Operation::ReadSession(row.id), now_ms)
                                .is_ok()
                        })
                        .cloned()
                        .collect(),
                ))
            }
            Syscall::SessionRead { session } => {
                self.kernel
                    .authorize(principal, Operation::ReadSession(session), now_ms)?;
                Ok(SyscallReply::Session(
                    self.kernel
                        .session(session)
                        .ok_or(GateError::UnknownSession)?
                        .clone(),
                ))
            }
            Syscall::Agents => {
                self.kernel
                    .authorize(principal, Operation::ReadProfiles, now_ms)?;
                let summaries = super::profiles::list()?;
                Ok(SyscallReply::Profiles(summaries))
            }
            Syscall::SessionFork {
                session,
                title,
                spec,
            } => {
                let entry = ExecutorEntrance::Fork(session);
                self.kernel
                    .authorize(principal, Operation::CreateExecutor(entry), now_ms)?;
                let workspace = self
                    .kernel
                    .session(session)
                    .ok_or(GateError::UnknownSession)?
                    .workspace;
                let destination = SessionRecord {
                    id: SessionId(rand::random()),
                    workspace,
                    title,
                    created_ms: now_ms,
                };
                self.spawn(
                    principal,
                    Start::Fork(ForkDestination {
                        source: session,
                        session: destination,
                    }),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::SessionHandoff { target, spec } => {
                let instance = self.resolve(principal, &target, Operation::ReadProc, now_ms)?;
                if self.kernel.proc(instance)?.host != self.kernel.host() {
                    return Err(GateError::Unsupported(
                        "remote handoff requires an exec connection".into(),
                    )
                    .into());
                }
                self.spawn(
                    principal,
                    Start::Existing(ExecutorEntrance::Handoff(instance)),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::ScheduleCreate { schedule } => {
                let operation = match schedule {
                    ScheduleRequest::Wake { target, at_ms } => {
                        return self.schedule_wake(principal, target, at_ms, now_ms).await;
                    }
                    ScheduleRequest::Independent { session, .. } => {
                        Operation::CreateExecutor(ExecutorEntrance::IndependentSchedule(session))
                    }
                };
                self.unsupported(principal, operation, now_ms)
            }
            Syscall::EnqueueInput {
                source,
                target,
                id,
                text,
            } => {
                self.enqueue_input(principal, source, &target, id, text, now_ms)
                    .await
            }
            _ => Err(GateError::InvalidRequest("unexpected Proc request routing".into()).into()),
        }
    }

    fn unsupported(
        &self,
        principal: &CallerPrincipal,
        operation: Operation,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.kernel.authorize(principal, operation, now_ms)?;
        Err(GateError::Unsupported(
            "independent scheduled launches are not available for Proc".into(),
        )
        .into())
    }

    fn register(
        &mut self,
        principal: &CallerPrincipal,
        path: &Path,
        id: Option<WorkspaceId>,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        self.kernel
            .authorize(principal, Operation::RegisterWorkspace, now_ms)?;
        let root = path.canonicalize().map_err(host_error)?;
        if root.starts_with(&self.profile_root) {
            return Err(
                GateError::InvalidRequest("workspace is inside the daemon profile".into()).into(),
            );
        }
        let identity = pty::workspace_identity(&root).map_err(host_error)?;
        if let Some(existing) = self.kernel.workspaces().find(|row| row.root == root) {
            if existing.identity != identity || id.is_some_and(|id| id != existing.id) {
                return Err(GateError::StaleWorkspace.into());
            }
            return Ok(SyscallReply::Workspace(existing.clone()));
        }
        let row = WorkspaceRegistration {
            id: id.unwrap_or_else(|| WorkspaceId(rand::random())),
            root,
            identity,
            generation: 1,
        };
        let mut next = Kernel::rehydrate(self.kernel.snapshot())?;
        next.register_workspace(principal, row.clone())?;
        if let Err(error) = self.store.write_workspaces(&next.snapshot().workspaces) {
            self.read_only = true;
            return Err(error);
        }
        self.kernel = next;
        Ok(SyscallReply::Workspace(row))
    }

    async fn create_session(
        &mut self,
        principal: &CallerPrincipal,
        workspace: WorkspaceId,
        title: String,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        let row = SessionRecord {
            id: SessionId(rand::random()),
            workspace,
            title,
            created_ms: now_ms,
        };
        let mut next = Kernel::rehydrate(self.kernel.snapshot())?;
        next.create_session(principal, row.clone(), now_ms)?;
        if let Err(error) = self.store.write_session(&row).await {
            self.read_only = true;
            return Err(error);
        }
        self.kernel = next;
        Ok(SyscallReply::Session(row))
    }

    async fn spawn(
        &mut self,
        principal: &CallerPrincipal,
        entry: Start,
        spec: SpawnRequest,
        socket: &Path,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        let sync_snapshots = matches!(entry, Start::SpawnWithPtySnapshots(_));
        if sync_snapshots
            && (!principal.is_human() || !matches!(spec.driver, DriverKind::Pty { .. }))
        {
            return Err(GateError::Unauthorized.into());
        }
        self.kernel.authorize(
            principal,
            Operation::CreateExecutor(entry.entrance()),
            now_ms,
        )?;
        let launch = if structured::supports(&spec.driver) {
            Some(structured::prepare(
                self.models.as_ref(),
                #[cfg(feature = "harnesses")]
                &self.profile_root,
                principal,
                &spec,
            )?)
        } else {
            None
        };
        let (spec, offered, admission) = if let Some(launch) = &launch {
            (
                spec,
                None,
                DriverAdmission {
                    account_authorized: true,
                    caps: launch.initial_caps(),
                    ..DriverAdmission::default()
                },
            )
        } else {
            let (spec, offered) = super::profiles::prepare(spec)?;
            let mut admission = DriverAdmission::native_pty();
            admission.account_authorized = matches!(spec.account_source, AccountSource::Default);
            (spec, offered, admission)
        };
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        let proc_id = ProcId(rand::random());
        let new_session = match &entry {
            Start::Fork(destination) => Some(destination.session.clone()),
            Start::Existing(_) | Start::SpawnWithPtySnapshots(_) => None,
        };
        let staged = match entry {
            Start::Existing(entrance) => {
                next.begin_execution(principal, entrance, spec, admission, proc_id, now_ms)?
            }
            Start::SpawnWithPtySnapshots(session) => next.begin_execution(
                principal,
                ExecutorEntrance::Spawn(session),
                spec,
                admission,
                proc_id,
                now_ms,
            )?,
            Start::Fork(destination) => {
                next.begin_fork(principal, destination, spec, admission, proc_id, now_ms)?
            }
        };
        let instance = staged.instance;
        let session = staged.session_id;
        let request = staged.request;
        let registered = next
            .workspace(staged.workspace_id)
            .ok_or(GateError::UnknownWorkspace)?;
        if registered.generation != staged.checkout_generation
            || pty::workspace_identity(&registered.root).map_err(host_error)? != registered.identity
        {
            return Err(GateError::StaleWorkspace.into());
        }

        if let Some(launch) = launch {
            let registered = registered.clone();
            #[cfg(feature = "harnesses")]
            let mcp = if matches!(
                request.driver,
                DriverKind::Acp { .. } | DriverKind::Direct { .. }
            ) {
                let token = ProcToken::from_bytes(rand::random());
                let claims =
                    ProcClaims::pty(instance, session, now_ms.saturating_add(TOKEN_TTL_MS));
                let program = std::env::current_exe().map_err(host_error)?;
                let socket = socket.to_str().ok_or_else(|| {
                    GateError::InvalidRequest("Proc MCP socket path must be UTF-8".into())
                })?;
                let server = octoii_harness_core::McpStdio {
                    name: "octoii".into(),
                    command: program,
                    args: vec!["exec".into(), "--proc-mcp".into()],
                    environment: BTreeMap::from([
                        ("OCTOII_SOCK".into(), socket.into()),
                        ("OCTOII_TOKEN".into(), token.encode_env().with(Clone::clone)),
                    ]),
                };
                Some((digest(&token), claims, server))
            } else {
                None
            };
            self.persist_start(&old, next, new_session).await?;
            #[cfg(feature = "harnesses")]
            let mcp = mcp.map(|(digest, claims, server)| {
                self.bearers.insert(digest, claims);
                server
            });
            self.structured.insert(
                instance,
                structured::start(
                    launch,
                    request,
                    registered,
                    admission,
                    #[cfg(feature = "harnesses")]
                    mcp,
                ),
            );
            self.index.register(instance);
            return Ok(SyscallReply::Spawned(self.kernel.proc(instance)?.clone()));
        }
        let mut launch = pty::spawn_spec(
            &request.program,
            &request.args,
            registered,
            request.initial_pty_size,
            &request.env_overrides,
        )
        .map_err(host_error)?;
        let record = next.proc(instance)?.clone();
        if sync_snapshots {
            pty_snapshots::authorize(&request, offered.as_ref(), &launch)?;
        }
        launch
            .env
            .insert("OCTOII_PROC_ID".into(), record.id.to_string().into());
        launch
            .env
            .insert("OCTOII_SESSION_ID".into(), session.to_string().into());
        let credential = if sync_snapshots {
            // No managed credentials may reach a program whose display is published.
            None
        } else {
            make_injection(
                principal,
                &record,
                &request,
                offered,
                socket,
                now_ms,
                &mut launch,
            )?
        };
        self.persist_start(&old, next, new_session).await?;
        let manager = match self.pty.primary().await {
            Ok(manager) => manager,
            Err(error) => {
                self.transition(
                    instance,
                    ProcState::Failed {
                        reason: error.to_string(),
                    },
                    now_ms,
                )
                .await?;
                return Err(error);
            }
        };
        let spawned = if sync_snapshots {
            manager
                .spawn_with_screen_observations(launch, pty_snapshots::filter(None))
                .await
        } else {
            manager.spawn(launch).await
        };
        let id = match spawned {
            Ok(id) => id,
            Err(error) => {
                if matches!(error, TermError::Disconnected | TermError::Io(_)) {
                    self.pty.invalidate();
                }
                let result = match error {
                    TermError::Rejected(_) | TermError::InvalidSize => ProcState::Failed {
                        reason: error.to_string(),
                    },
                    _ => ProcState::Unknown,
                };
                self.transition(instance, result, now_ms).await?;
                return Err(host_error(error));
            }
        };
        let handle = manager
            .get(id)
            .ok_or_else(|| GateError::Driver("spawned holder terminal is missing".into()))?;
        let info = handle.info();
        let state = LocalProcState {
            instance,
            pid: info.identity.pid,
            start_time: info.identity.start_time,
            holder_gen: manager.holder_generation(),
            holder_socket_path: self.pty.socket(manager.holder_generation()),
            terminal_id: id.0,
            provider_session_id: None,
        };
        let mut terminal = HeldTerminal {
            handle,
            binding: state,
            pgid: info.identity.pgid,
            credential,
            checkpoint_position: None,
        };
        let position = terminal.checkpoint_position();
        let mut binding = terminal.binding_record();
        binding.parser = terminal.handle.checkpoint();
        self.store.write_binding(&binding)?;
        terminal.checkpoint_position = Some(position);
        if let Some(credential) = &terminal.credential {
            self.bearers
                .insert(credential.digest, credential.claims.clone());
        }
        self.terms.insert(instance, terminal);
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        next.complete_start(instance, admission, now_ms)?;
        self.publish(&old, next).await?;
        if let Some(input) = &request.initial_input {
            let receipt = self
                .handle(instance)?
                .send_injected(
                    InjectorPrincipal::authorized_by_host(),
                    input,
                    octoii_term::DeliveryMode::PasteAndEnter {
                        paste_gap: Duration::from_millis(80),
                    },
                )
                .await;
            if !matches!(receipt, Ok(octoii_term::SendOutcome::Written)) {
                return Err(GateError::Driver(format!(
                    "Proc {} started but initial input was not confirmed",
                    record.display_ref
                ))
                .into());
            }
        }
        self.refresh(instance, now_ms).await?;
        Ok(SyscallReply::Spawned(self.kernel.proc(instance)?.clone()))
    }

    async fn persist_start(
        &mut self,
        old: &KernelSnapshot,
        next: Kernel,
        session: Option<SessionRecord>,
    ) -> Result<()> {
        if let Some(session) = session
            && let Err(error) = self.store.write_session(&session).await
        {
            self.read_only = true;
            return Err(error);
        }
        self.publish(old, next).await
    }

    async fn complete_structured_start(
        &mut self,
        instance: ProcInstance,
        session: structured::Session,
        admission: DriverAdmission,
        input: Option<String>,
        now_ms: u64,
    ) -> Result<()> {
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        next.complete_start(instance, admission, now_ms)?;
        next.transition(instance, ProcState::Idle, now_ms)?;
        self.publish(&old, next).await?;
        self.structured
            .insert(instance, StructuredProc::Idle(session));
        if let Some(input) = input {
            self.start_structured_run(instance, &input, now_ms).await?;
        }
        Ok(())
    }

    async fn start_structured_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
    ) -> Result<()> {
        self.start_queued_run(instance, text, now_ms, None).await
    }

    async fn start_queued_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        delivery: Option<&octoii_storage::OutboxMessage>,
    ) -> Result<()> {
        self.ensure_writer()?;
        if text.len() > structured::MAX_PROMPT_BYTES {
            return Err(GateError::InvalidRequest("prompt exceeds the input budget".into()).into());
        }
        if !matches!(
            self.structured.get(&instance),
            Some(StructuredProc::Idle(_))
        ) {
            return Err(
                GateError::Unsupported("structured session is busy or unavailable".into()).into(),
            );
        }
        let record = self.kernel.proc(instance)?;
        let previous = if record.driver == DriverKind::Builtin {
            self.store.builtin_context(record).await?
        } else {
            None
        };
        let session_id = record.session_id;
        let generation = self.checkout_generation(session_id)?;
        let dispatch = self
            .store
            .reserve_dispatch(record, text, delivery, generation)
            .await?;
        let tool_gateway = ToolGateway {
            state: self.tool_state.clone(),
            principal: CallerPrincipal::from_proc_claims(ProcClaims::pty(
                instance,
                record.session_id,
                now_ms.saturating_add(5 * 60 * 1000),
            )),
            socket: self.tool_socket.clone(),
            clock: self.clock,
        };
        self.transition(instance, ProcState::Running, now_ms)
            .await?;
        let approval = dispatch.approved_until.map(|_| ApprovalDispatchGate {
            state: self.tool_state.clone(),
            session: session_id,
            instance,
            generation,
            dispatch: dispatch.clone(),
        });
        let Some(StructuredProc::Idle(session)) = self.structured.remove(&instance) else {
            unreachable!("checked while holding the runtime lock");
        };
        let live = self.transcripts.start(instance, dispatch.id);
        self.structured.insert(
            instance,
            StructuredProc::Running {
                task: structured::start_run(
                    session,
                    dispatch.id,
                    text.to_owned(),
                    previous,
                    tool_gateway,
                    approval,
                    live.publisher(),
                ),
                dispatch,
                live,
            },
        );
        Ok(())
    }

    async fn stop(
        &mut self,
        principal: &CallerPrincipal,
        target: &ProcRef,
        cascade: Cascade,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        let instance = self.resolve(principal, target, Operation::KillProc, now_ms)?;
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        let accepted = next.begin_stop(principal, instance, cascade, now_ms)?;
        for target in &accepted {
            if next.proc(*target)?.host != self.kernel.host() {
                return Err(GateError::Unsupported(
                    "remote stop requires an exec connection".into(),
                )
                .into());
            }
        }
        self.publish(&old, next).await?;
        let mut stopped = Vec::new();
        for instance in accepted {
            if let Some(session) = self.structured.remove(&instance) {
                drop(session);
                self.store
                    .reconcile_dispatch(self.kernel.proc(instance)?)
                    .await?;
                self.transition(instance, ProcState::Unknown, now_ms)
                    .await?;
                continue;
            }
            if let Some(term) = self.terms.get(&instance) {
                let receipt = term
                    .handle
                    .kill(
                        ControlPrincipal::authorized_by_host(),
                        Duration::from_secs(1),
                    )
                    .await;
                match receipt {
                    Ok(receipt) => {
                        self.transition(
                            instance,
                            ProcState::Exited {
                                code: receipt.exit.code,
                            },
                            now_ms,
                        )
                        .await?;
                        stopped.push(instance);
                    }
                    Err(error) => {
                        self.transition(instance, ProcState::Unknown, now_ms)
                            .await?;
                        return Err(host_error(error));
                    }
                }
            }
        }
        Ok(SyscallReply::Stopped(stopped))
    }

    async fn publish(&mut self, old: &KernelSnapshot, next: Kernel) -> Result<()> {
        if let Err(error) = self.store.write_procs(old, &next.snapshot()).await {
            self.read_only = true;
            return Err(error);
        }
        self.kernel = next;
        Ok(())
    }

    async fn transition(
        &mut self,
        instance: ProcInstance,
        status: ProcState,
        now_ms: u64,
    ) -> Result<()> {
        self.ensure_writer()?;
        if self.kernel.proc(instance)?.state == status {
            return Ok(());
        }
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        next.transition(instance, status, now_ms)?;
        self.publish(&old, next).await
    }

    async fn refresh(&mut self, instance: ProcInstance, now_ms: u64) -> Result<()> {
        if let Some(proc) = self.structured.remove(&instance) {
            return self.refresh_structured(instance, proc, now_ms).await;
        }
        let record = self.kernel.proc(instance)?;
        if !self.read_only
            && let Some(term) = self.terms.get(&instance)
        {
            while let Some(screen) = term.handle.screen_observation() {
                if let Some(trigger) = pty_snapshots::trigger(screen.boundary)
                    && let Err(error) = self
                        .store
                        .append_pty_snapshot(record, trigger, screen.text.clone())
                        .await
                {
                    tracing::warn!(proc = %record.id, %error, "could not publish settled PTY snapshot");
                    break;
                }
                term.handle.acknowledge_screen_observation(&screen);
            }
        }
        if !record.state.is_terminal()
            && let Some(term) = self.terms.get(&instance)
            && let Some(status) = terminal::process_state(term.handle.info().state)
        {
            self.transition(instance, status, now_ms).await?;
        }
        Ok(())
    }

    async fn publish_pty_snapshot(
        &mut self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        use octoii_core::proc_kernel::PtySnapshotReceipt;

        self.ensure_writer()?;
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        self.refresh(target, now_ms).await?;
        let record = self.kernel.proc(target)?;
        let text = if let Some(term) = self.terms.get(&target) {
            term.handle.observe_screen_now().await.map_err(host_error)?
        } else {
            None
        };
        let receipt = if let Some(text) = text {
            self.store
                .append_pty_snapshot(record, pty_snapshots::Trigger::Manual, text)
                .await?
        } else {
            PtySnapshotReceipt::Unavailable
        };
        Ok(SyscallReply::PtySnapshotPublished(receipt))
    }

    async fn refresh_structured(
        &mut self,
        instance: ProcInstance,
        proc: StructuredProc,
        now_ms: u64,
    ) -> Result<()> {
        match proc {
            StructuredProc::Starting {
                task,
                mut admission,
                input,
            } if task.is_finished() => {
                return match task.finish().await.and_then(|result| result) {
                    Ok((session, caps)) => {
                        admission.caps = caps;
                        self.complete_structured_start(instance, session, admission, input, now_ms)
                            .await
                    }
                    Err(error) => {
                        self.transition(instance, ProcState::Unknown, now_ms)
                            .await?;
                        Err(error)
                    }
                };
            }
            StructuredProc::Running {
                task,
                mut dispatch,
                live,
            } if task.is_finished() => {
                let finished = task.finish().await.ok();
                let run = finished.as_ref().and_then(|(_, run)| run.as_ref());
                let (status, items) = run.map_or((NoticeKind::Unknown, &[][..]), |run| {
                    (run.status, run.items.as_slice())
                });
                if status != NoticeKind::Expired
                    && let Err(error) = self.store.maintain_dispatch(&mut dispatch).await
                {
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                let record = self.kernel.proc(instance)?;
                if let Err(error) = self
                    .store
                    .finish_dispatch(record, &dispatch, status, items)
                    .await
                {
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                live.commit(items);
                if matches!(
                    status,
                    NoticeKind::Completed | NoticeKind::Cancelled | NoticeKind::Expired
                ) && let Some((session, _)) = finished
                {
                    self.transition(instance, ProcState::Idle, now_ms).await?;
                    self.structured
                        .insert(instance, StructuredProc::Idle(session));
                    return Ok(());
                }
                let state = match status {
                    NoticeKind::NeedsHandoff => ProcState::NeedsHandoff {
                        reason: "Provider interaction requires handoff".into(),
                    },
                    _ => ProcState::Unknown,
                };
                return self.transition(instance, state, now_ms).await;
            }
            StructuredProc::Running {
                task,
                mut dispatch,
                live,
            } => {
                if let Err(error) = self.store.maintain_dispatch(&mut dispatch).await {
                    drop(task);
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                self.structured.insert(
                    instance,
                    StructuredProc::Running {
                        task,
                        dispatch,
                        live,
                    },
                );
            }
            StructuredProc::Idle(session) if session.is_closed() => {
                return self.transition(instance, ProcState::Unknown, now_ms).await;
            }
            proc => {
                self.structured.insert(instance, proc);
            }
        }
        Ok(())
    }

    async fn abandon_structured(
        &mut self,
        instance: ProcInstance,
        error: &ProcRpcError,
        now_ms: u64,
    ) -> Result<()> {
        if matches!(
            error,
            ProcRpcError::Store(octoii_storage::StoreError::EpochFenced(_))
        ) {
            // The signed Session state belongs to the current writer. Stop
            // advertising this host's old execution while leaving that state alone.
            return Ok(self
                .kernel
                .transition(instance, ProcState::Unknown, now_ms)?);
        }
        self.transition(instance, ProcState::Unknown, now_ms).await
    }

    async fn refresh_index(&mut self) -> Result<()> {
        let Some((instance, after)) = self.index.next_stream() else {
            return Ok(());
        };
        let Ok(record) = self.kernel.proc(instance) else {
            self.index.remove(instance);
            return Ok(());
        };
        let page = match self.store.transcript(record, after).await {
            Ok(page) => page,
            Err(ProcRpcError::Store(
                octoii_storage::StoreError::Unauthorized
                | octoii_storage::StoreError::VolumeTombstoned,
            )) => {
                self.index.remove(instance);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        self.index.apply(instance, page);
        Ok(())
    }

    async fn search_transcripts(
        &self,
        principal: &CallerPrincipal,
        query: &str,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.kernel
            .authorize(principal, Operation::ListProcesses, now_ms)?;
        let query = TranscriptIndex::query(query)
            .ok_or_else(|| GateError::InvalidRequest("invalid transcript search text".into()))?;
        let records = self.kernel.processes().filter(|record| {
            self.kernel
                .authorize(principal, Operation::ReadProc(record.instance()), now_ms)
                .is_ok()
        });
        let mut hits = Vec::new();
        let mut readable = BTreeMap::new();
        for entry in self.index.matches(records, &query) {
            let granted = match readable.get(&entry.session) {
                Some(granted) => *granted,
                None => {
                    let granted = self.store.can_read_session(entry.session).await;
                    readable.insert(entry.session, granted);
                    granted
                }
            };
            if granted {
                hits.push(entry);
                if hits.len() == 50 {
                    break;
                }
            }
        }
        Ok(SyscallReply::TranscriptMatches(hits))
    }

    async fn recover(&mut self, now_ms: u64) -> Result<()> {
        self.recover_workspace_relocation(now_ms)?;
        let records: Vec<_> = self.kernel.processes().cloned().collect();
        let mut groups = BTreeMap::<u64, Vec<(ProcRecord, LocalBinding)>>::new();
        for record in records {
            let instance = record.instance();
            if record.driver.has_transcript() {
                self.index.register(instance);
            }
            if record.host != self.kernel.host() {
                if record.driver == DriverKind::RemoteCommand
                    && record.state == ProcState::Starting
                    && let Err(error) = self.transition(instance, ProcState::Unknown, now_ms).await
                {
                    tracing::warn!(%error, proc = %record.id, "interrupted remote launch could not be projected");
                }
                continue;
            }

            if matches!(
                record.driver,
                DriverKind::Acp { .. } | DriverKind::Direct { .. } | DriverKind::Builtin
            ) && let Err(error) = self.store.reconcile_dispatch(&record).await
            {
                if matches!(
                    error,
                    ProcRpcError::Store(octoii_storage::StoreError::EpochFenced(_))
                ) {
                    if !record.state.is_terminal() {
                        self.abandon_structured(instance, &error, now_ms).await?;
                    }
                    continue;
                }
                return Err(error);
            }
            if let Some(binding) = self.store.load_binding(instance.proc_id)? {
                if binding.state.instance != instance
                    || binding.state.holder_socket_path != self.pty.socket(binding.state.holder_gen)
                {
                    if !record.state.is_terminal() {
                        self.transition(instance, ProcState::Unknown, now_ms)
                            .await?;
                    }
                    continue;
                }
                groups
                    .entry(binding.state.holder_gen)
                    .or_default()
                    .push((record, binding));
            } else if !record.state.is_terminal() {
                self.transition(instance, ProcState::Unknown, now_ms)
                    .await?;
            }
        }
        let current = self.pty.current_generation().map_err(host_error)?;
        for (generation, mut rows) in groups {
            let checkpoints = rows
                .iter_mut()
                .filter_map(|(_, binding)| binding.parser.take())
                .collect();
            match self.pty.reclaim(generation, current, checkpoints).await {
                Ok(manager) => {
                    for (record, binding) in rows {
                        self.recover_term(&manager, record, binding, now_ms).await?;
                    }
                }
                Err(error) => {
                    let status = launch_failure(&error);
                    for (record, _) in rows {
                        if !record.state.is_terminal() {
                            self.transition(record.instance(), status.clone(), now_ms)
                                .await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn recover_term(
        &mut self,
        manager: &TermManager,
        record: ProcRecord,
        binding: LocalBinding,
        now_ms: u64,
    ) -> Result<()> {
        let instance = record.instance();
        let Some(handle) = manager.get(TermId(binding.state.terminal_id)) else {
            if !record.state.is_terminal() {
                self.transition(instance, ProcState::Lost, now_ms).await?;
            }
            return Ok(());
        };
        let info = handle.info();
        if info.identity.pid != binding.state.pid
            || info.identity.start_time != binding.state.start_time
            || info.identity.pgid != binding.pgid
        {
            if !record.state.is_terminal() {
                self.transition(instance, ProcState::Unknown, now_ms)
                    .await?;
            }
            return Ok(());
        }
        if !record.state.is_terminal() {
            if let Some(status) = terminal::process_state(info.state) {
                self.transition(instance, status, now_ms).await?;
            } else if matches!(record.state, ProcState::Starting | ProcState::Unknown)
                && !self.kernel.is_stopping(instance)
            {
                let old = self.kernel.snapshot();
                let mut next = Kernel::rehydrate(old.clone())?;
                next.complete_start(instance, DriverAdmission::native_pty(), now_ms)?;
                self.publish(&old, next).await?;
            }
        }
        if let Some(credential) = &binding.credential
            && credential.claims.instance == instance
            && credential.claims.session == record.session_id
            && record.kind == ProcKind::Agent
            && credential.claims.expires_ms > now_ms
            && info.state == TermState::Running
            && !self.kernel.is_stopping(instance)
            && self.kernel.proc(instance)?.state.accepts_input()
        {
            self.bearers
                .insert(credential.digest, credential.claims.clone());
        }
        self.terms.insert(
            instance,
            HeldTerminal {
                handle,
                binding: binding.state,
                pgid: binding.pgid,
                credential: binding.credential,
                checkpoint_position: None,
            },
        );
        Ok(())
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
mod tests {
    mod mobile_approval_golden {
        include!("mobile_approval_golden.rs");
    }

    use super::*;
    use octoii_client::proc_os::TranscriptFrame;
    use octoii_core::proc_kernel::{
        AccessMode, DirectProvider, DriverRequirements, TranscriptContent, TranscriptItem,
        TranscriptPage, TranscriptPosition, TranscriptProjection,
    };
    use std::os::unix::fs::PermissionsExt;

    const ACP_AGENT: &str = r#"
import json, os, sys

version = int(sys.argv[1])

def emit(**frame):
    print(json.dumps(dict(jsonrpc="2.0", **frame)), flush=True)

def update(**fields):
    emit(method="session/update", params=dict(sessionId="fixture", update=fields))

for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    if method == "initialize":
        assert req["params"]["protocolVersion"] in (2, version)
        emit(id=req["id"], result=dict(protocolVersion=version, info=dict(name="fixture", version="1"), capabilities=dict(session=dict(mcp=dict(stdio={})))))
    elif method == "session/new":
        assert os.getcwd() == req["params"]["cwd"]
        servers = req["params"].get("mcpServers", [])
        if servers:
            assert len(servers) == 1 and servers[0]["name"] == "octoii"
            assert servers[0]["args"] == ["exec", "--proc-mcp"]
            values = {entry["name"]: entry["value"] for entry in servers[0]["env"]}
            with os.fdopen(os.open("fixture-tool-token", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as out:
                out.write(values["OCTOII_TOKEN"])
        emit(id=req["id"], result=dict(sessionId="fixture"))
    elif method == "session/prompt":
        text = req["params"]["prompt"][0]["text"]
        if version == 2:
            assert len(req["params"]["idempotencyKey"]) == 32
            emit(id=req["id"], result=dict(messageId="submitted"))
            update(sessionUpdate="user_message_chunk", messageId="submitted", content=dict(type="text", text=text))
            update(sessionUpdate="state_update", state="running")
        else:
            update(sessionUpdate="user_message_chunk", content=dict(type="text", text=text))
        if text == "hold":
            with open("prompt-received", "w"):
                pass
            continue
        chunks = ["x"] * 96 if text == "overflow" else ["durable answer"]
        if "--echo-prompt" in sys.argv[2:]:
            chunks = ["ACP received: " + text]
        if version == 2:
            for chunk in chunks:
                update(sessionUpdate="agent_message_chunk", messageId="answer", content=dict(type="text", text=chunk))
            update(sessionUpdate="state_update", state="idle", stopReason="end_turn")
        else:
            for chunk in chunks:
                update(sessionUpdate="agent_message_chunk", content=dict(type="text", text=chunk))
            emit(id=req["id"], result=dict(stopReason="end_turn"))
"#;

    const DIRECT_AGENT: &str = r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
is_claude = "app-server" not in args
if args == ["--version"]:
    print("2.1.332 (Claude Code)")
    sys.exit()

def send(**frame):
    print(json.dumps(frame), flush=True)

def notification(method, **params):
    send(method=method, params=params)

for line in sys.stdin:
    frame = json.loads(line)
    if not is_claude:
        method = frame["method"]
        params = frame.get("params", {})
        if method == "initialized":
            continue
        result = {}
        if method == "initialize":
            result = dict(userAgent="octoii_harness/0.172.0 (fixture)")
        elif method == "account/read":
            result = dict(account=dict(type="apiKey"), requiresOpenaiAuth=True)
        elif method == "config/read":
            result = dict(config={})
        elif method == "thread/start":
            assert params["sandbox"] == "workspace-write"
            result = dict(thread=dict(id="native", cwd=params["cwd"], status=dict(type="idle")))
        elif method == "mcpServerStatus/list":
            result = dict(data=[dict(name="octoii", runtimeStatus="connected")], nextCursor=None)
        elif method == "turn/start":
            send(id=frame["id"], result=dict(turn=dict(id="turn", status="inProgress")))
            notification("item/agentMessage/delta", threadId="native", turnId="turn", delta="native output")
            notification("turn/completed", threadId="native", turn=dict(id="turn", status="completed"))
            continue
        send(id=frame["id"], result=result)
    elif frame["type"] == "control_request":
        request = frame["request"]["subtype"]
        response = {}
        if request == "initialize":
            response = dict(claude_code_version="2.1.332", current_permission_mode="default",
                            account=dict(apiProvider="firstParty", apiKeySource="ANTHROPIC_API_KEY"))
        elif request == "mcp_set_servers":
            assert list(frame["request"]["servers"]) == ["octoii"]
            response = dict(added=["octoii"], errors={})
        elif request == "mcp_status":
            response = dict(mcpServers=[dict(name="octoii", status="connected")])
        send(type="control_response", response=dict(subtype="success", request_id=frame["request_id"], response=response))
    elif frame["type"] == "user":
        session = frame["session_id"]
        send(type="assistant", session_id=session,
             message=dict(id="m1", content=[dict(type="text", text="native output")]))
        send(type="result", session_id=session, subtype="success", is_error=False)
"#;

    async fn call(runtime: &Runtime, syscall: Syscall) -> SyscallReply {
        runtime
            .call(&CallerPrincipal::human_root(), syscall)
            .await
            .unwrap()
    }

    async fn workspace_session(runtime: &Runtime, path: &Path) -> SessionId {
        let SyscallReply::Workspace(workspace) = call(
            runtime,
            Syscall::WorkspaceRegister {
                path: path.to_owned(),
                id: None,
            },
        )
        .await
        else {
            panic!("expected a registered workspace");
        };
        let SyscallReply::Session(session) = call(
            runtime,
            Syscall::SessionCreate {
                workspace: workspace.id,
                title: "ACP fixture".into(),
            },
        )
        .await
        else {
            panic!("expected a Session");
        };
        session.id
    }

    fn acp_spec(version: u8) -> SpawnRequest {
        SpawnRequest {
            program: "/usr/bin/env".into(),
            args: vec![
                "python3".into(),
                "-c".into(),
                ACP_AGENT.into(),
                version.to_string(),
            ],
            kind: ProcKind::Agent,
            driver: DriverKind::Acp {
                extension_id: "stdio".into(),
            },
            access_mode: AccessMode::Full,
            ..SpawnRequest::default()
        }
    }

    async fn spawn(runtime: &Runtime, session: SessionId, version: u8) -> ProcRef {
        let SyscallReply::Spawned(proc) = call(
            runtime,
            Syscall::Spawn {
                session,
                spec: acp_spec(version),
            },
        )
        .await
        else {
            panic!("expected a spawned Proc");
        };
        assert_eq!(proc.state, ProcState::Starting);
        proc.id.to_string().parse().unwrap()
    }

    #[tokio::test]
    async fn acp_mounts_a_per_instance_gateway_with_session_scoped_access() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let directory = tempfile::tempdir().unwrap();
                let workspace = tempfile::tempdir().unwrap();
                let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
                let runtime = Runtime::open(&profile, directory.path().join("proc.sock"), None)
                    .await
                    .unwrap();
                let session = workspace_session(&runtime, workspace.path()).await;
                let other = workspace_session(&runtime, workspace.path()).await;
                for version in [2, 1] {
                    let target = spawn(&runtime, session, version).await;
                    wait_idle(&runtime, &target).await;
                    let path = workspace.path().join("fixture-tool-token");
                    let credential = ProcCredential::Proc(
                        ProcToken::parse_env(&std::fs::read_to_string(&path).unwrap()).unwrap(),
                    );
                    std::fs::remove_file(path).unwrap();
                    let Dispatch::Reply(SyscallReply::ToolValue { json }) = runtime
                        .dispatch(
                            credential.clone(),
                            Syscall::ExecuteProc {
                                code: format!(
                                    r#"return await tools.session.read({{session:"{session}"}})"#
                                ),
                            },
                        )
                        .await
                        .unwrap()
                    else {
                        panic!("expected tool output");
                    };
                    assert!(json.contains("ACP fixture"));
                    assert!(matches!(
                        runtime
                            .dispatch(
                                credential.clone(),
                                Syscall::ExecuteProc {
                                    code: format!(
                                        r#"return await tools.session.read({{session:"{other}"}})"#
                                    ),
                                }
                            )
                            .await,
                        Err(ProcRpcError::Gate(GateError::Driver(_)))
                    ));
                    call(
                        &runtime,
                        Syscall::Kill {
                            target,
                            cascade: Cascade::No,
                        },
                    )
                    .await;
                    assert!(matches!(
                        runtime
                            .dispatch(
                                credential,
                                Syscall::ExecuteProc {
                                    code: "return 1".into()
                                }
                            )
                            .await,
                        Err(ProcRpcError::Gate(
                            GateError::Unauthorized | GateError::Stopping
                        ))
                    ));
                }
            })
            .await;
    }

    #[tokio::test]
    async fn queued_input_and_alarm_dispatch_once_to_the_existing_instance() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let directory = tempfile::tempdir().unwrap();
                let workspace = tempfile::tempdir().unwrap();
                let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
                let runtime = Runtime::open(&profile, directory.path().join("proc.sock"), None)
                    .await
                    .unwrap();
                let source = workspace_session(&runtime, workspace.path()).await;
                let destination = workspace_session(&runtime, workspace.path()).await;
                let target = spawn(&runtime, destination, 2).await;
                wait_idle(&runtime, &target).await;
                let SyscallReply::Process(record) = call(
                    &runtime,
                    Syscall::Get {
                        target: target.clone(),
                    },
                )
                .await
                else {
                    panic!("expected a Proc");
                };
                let id = octoii_core::proc_kernel::DispatchId([91; 16]);
                let outbox = Syscall::EnqueueInput {
                    source,
                    target: target.clone(),
                    id,
                    text: "durably queued".into(),
                };
                let wake = Syscall::ScheduleCreate {
                    schedule: ScheduleRequest::Wake {
                        target: record.instance(),
                        at_ms: runtime.now(),
                    },
                };
                for (expected, count) in [(&outbox, 2), (&wake, 4)] {
                    assert_eq!(call(&runtime, expected.clone()).await, SyscallReply::Ack);
                    tokio::time::timeout(Duration::from_secs(8), async {
                        loop {
                            runtime.tick().await;
                            if transcript(&runtime, &target, None).await.items.len() == count {
                                break;
                            }
                            sleep(Duration::from_millis(20)).await;
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(call(&runtime, expected.clone()).await, SyscallReply::Ack);
                }
                for _ in 0..12 {
                    runtime.tick().await;
                    sleep(Duration::from_millis(20)).await;
                }
                let items = transcript(&runtime, &target, None).await.items;
                assert_eq!(items.len(), 4);
                assert_eq!(items[0].1.dispatch_id, Some(id));
                assert_eq!(items[1].1.dispatch_id, Some(id));
                assert_ne!(items[2].1.dispatch_id, Some(id));
                let SyscallReply::Process(after) = call(&runtime, Syscall::Get { target }).await
                else {
                    panic!("expected a Proc");
                };
                assert_eq!(after.instance(), record.instance());
                assert_eq!(after.spawned_by, record.spawned_by);
            })
            .await;
    }

    async fn wait_idle(runtime: &Runtime, target: &ProcRef) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let SyscallReply::Process(proc) = call(
                    runtime,
                    Syscall::Get {
                        target: target.clone(),
                    },
                )
                .await
                else {
                    panic!("expected a Proc");
                };
                match proc.state {
                    ProcState::Idle => return,
                    ProcState::Starting | ProcState::Running => sleep(POLL).await,
                    state => panic!("unexpected ACP Proc state {state:?}"),
                }
            }
        })
        .await
        .unwrap();
    }

    async fn transcript(runtime: &Runtime, target: &ProcRef, after: Option<u64>) -> TranscriptPage {
        let SyscallReply::Transcript(page) = call(
            runtime,
            Syscall::Transcript {
                target: target.clone(),
                after,
            },
        )
        .await
        else {
            panic!("expected a transcript page");
        };
        page
    }

    async fn proc_record(runtime: &Runtime, target: &ProcRef) -> ProcRecord {
        let SyscallReply::Process(record) = call(
            runtime,
            Syscall::Get {
                target: target.clone(),
            },
        )
        .await
        else {
            panic!("expected a Proc");
        };
        record
    }

    async fn next_transcript(runtime: &Runtime, tail: &mut TranscriptTail) -> TranscriptFrame {
        tokio::time::timeout(Duration::from_secs(5), tail.next(runtime))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn expect_live_message(
        runtime: &Runtime,
        tail: &mut TranscriptTail,
        markdown: &str,
    ) -> TranscriptProjection {
        let mut projection = TranscriptProjection::default();
        loop {
            let TranscriptFrame::Live(delta) = next_transcript(runtime, tail).await else {
                panic!("expected a live delta ahead of the committed log");
            };
            assert_eq!(
                projection.apply_live(delta),
                octoii_core::proc_kernel::TranscriptApply::Updated
            );
            if projection.items().any(|item| {
                matches!(&item.content, TranscriptContent::Message { markdown: text, .. } if text == markdown)
            }) {
                return projection;
            }
        }
    }

    async fn committed_items(
        runtime: &Runtime,
        tail: &mut TranscriptTail,
        count: usize,
    ) -> Vec<(u64, TranscriptItem)> {
        let mut got = Vec::new();
        while got.len() < count {
            match next_transcript(runtime, tail).await {
                TranscriptFrame::Live(_) => {}
                TranscriptFrame::Committed { seq, item } => got.push((seq, item)),
                other => panic!("unexpected transcript frame {other:?}"),
            }
        }
        got
    }

    #[tokio::test]
    async fn acp_stdio_procs_commit_v2_and_v1_runs_and_reopen_the_transcript() {
        tokio::task::LocalSet::new()
            .run_until(acp_stdio_round_trip())
            .await;
    }

    async fn acp_stdio_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let socket = directory.path().join("proc.sock");
        let runtime = Runtime::open(&profile, socket.clone(), None).await.unwrap();
        let mut records = Vec::new();
        for version in [2, 1] {
            let session = workspace_session(&runtime, workspace.path()).await;
            let target = spawn(&runtime, session, version).await;
            wait_idle(&runtime, &target).await;
            let proc = proc_record(&runtime, &target).await;
            let host = CallerPrincipal::human_root();
            let mut live = runtime
                .open_transcript(&host, proc.instance(), None)
                .await
                .unwrap();
            for run in 0..2 {
                let reply = call(
                    &runtime,
                    Syscall::Send {
                        target: target.clone(),
                        text: "unindexed user input".into(),
                        mode: DeliveryMode::Queue,
                    },
                )
                .await;
                assert_eq!(reply, SyscallReply::Sent(SendReceipt::Queued));
                if run == 0 {
                    expect_live_message(&runtime, &mut live, "durable answer").await;
                    let mut joined = runtime
                        .open_transcript(&host, proc.instance(), None)
                        .await
                        .unwrap();
                    expect_live_message(&runtime, &mut joined, "durable answer").await;
                }
                wait_idle(&runtime, &target).await;
            }
            let page = transcript(&runtime, &target, None).await;
            assert!(!page.cold_gap);
            assert_eq!(committed_items(&runtime, &mut live, 4).await, page.items);
            assert_eq!(
                page.items.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
                [1, 2, 3, 4]
            );
            assert_eq!(
                transcript(&runtime, &target, Some(2)).await.items,
                page.items[2..]
            );
            for run in page.items.as_chunks::<2>().0 {
                assert!(
                    matches!(&run[0].1.content, TranscriptContent::Message { markdown, .. } if markdown == "durable answer")
                );
                assert_eq!(run[0].1.dispatch_id, run[1].1.dispatch_id);
                assert!(run[0].1.dispatch_id.is_some());
            }
            assert_ne!(page.items[0].1.dispatch_id, page.items[2].1.dispatch_id);
            records.push((target, page));
        }
        drop(runtime);
        let reopened = Runtime::open(&profile, socket, None).await.unwrap();
        for (target, page) in records {
            assert_eq!(transcript(&reopened, &target, None).await, page);
            reopened.tick().await;
        }
        let SyscallReply::TranscriptMatches(matches) = call(
            &reopened,
            Syscall::SearchTranscripts {
                query: "DURABLE".into(),
            },
        )
        .await
        else {
            panic!("expected transcript hits");
        };
        assert_eq!(matches.len(), 4);
        assert_ne!(matches[0].session, matches[3].session);
        assert_eq!(
            call(
                &reopened,
                Syscall::SearchTranscripts {
                    query: "unindexed".into()
                }
            )
            .await,
            SyscallReply::TranscriptMatches(Vec::new())
        );
    }

    #[tokio::test]
    async fn transcript_lag_replays_once_and_credentials_stay_bound_to_the_proc() {
        tokio::task::LocalSet::new()
            .run_until(transcript_lag_round_trip())
            .await;
    }

    async fn transcript_lag_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let socket = directory.path().join("proc.sock");
        let runtime = Rc::new(Runtime::open(&profile, socket.clone(), None).await.unwrap());
        let session = workspace_session(&runtime, workspace.path()).await;
        let target = spawn(&runtime, session, 2).await;
        wait_idle(&runtime, &target).await;
        let instance = proc_record(&runtime, &target).await.instance();
        let other_session = workspace_session(&runtime, workspace.path()).await;
        let other = spawn(&runtime, other_session, 2).await;
        wait_idle(&runtime, &other).await;
        let other = proc_record(&runtime, &other).await.instance();
        let token = ProcToken::from_bytes([23; 32]);
        runtime.state.lock().await.bearers.insert(
            digest(&token),
            ProcClaims::pty(instance, session, runtime.now() + 30_000),
        );
        let follow = |target| Syscall::FollowTranscript {
            target,
            after: None,
        };
        assert!(matches!(
            runtime
                .dispatch(ProcCredential::Host([0; 32]), follow(instance))
                .await,
            Err(ProcRpcError::Unauthorized)
        ));
        let credential = ProcCredential::Proc(token);
        let stale = ProcInstance {
            instance_gen: instance.instance_gen + 1,
            ..instance
        };
        for denied in [other, stale] {
            assert!(matches!(
                runtime.dispatch(credential.clone(), follow(denied)).await,
                Err(ProcRpcError::Gate(GateError::Unauthorized))
            ));
        }
        let Dispatch::Transcript(mut slow) = runtime
            .dispatch(credential.clone(), follow(instance))
            .await
            .unwrap()
        else {
            panic!("expected a tail");
        };
        for prompt in ["first", "overflow"] {
            call(
                &runtime,
                Syscall::Send {
                    target: target.clone(),
                    text: prompt.into(),
                    mode: DeliveryMode::Queue,
                },
            )
            .await;
            wait_idle(&runtime, &target).await;
        }
        let page = transcript(&runtime, &target, None).await;
        assert_eq!(page.items.len(), 4);
        assert_eq!(committed_items(&runtime, &mut slow, 4).await, page.items);
        assert_eq!(
            next_transcript(&runtime, &mut slow).await,
            TranscriptFrame::ResyncRequired
        );
        assert!(slow.next(&runtime).await.unwrap().is_none());
        assert!(
            matches!(&page.items[2].1.content, TranscriptContent::Message { markdown, .. } if markdown == &"x".repeat(96))
        );

        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = octoii_client::proc_os::ProcClient::new(socket, credential);
        let serve = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (_closing, receiver) = watch::channel(());
            super::super::connection(stream, runtime, receiver)
                .await
                .unwrap();
        };
        let replay = async {
            let mut resumed = client.follow_transcript(instance, Some(2)).await.unwrap();
            for (seq, item) in page.items.into_iter().skip(2) {
                assert_eq!(
                    resumed.next_frame().await.unwrap(),
                    Some(TranscriptFrame::Committed { seq, item })
                );
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, replay);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn acp_refuses_unverified_native_subagent_barriers_and_never_replays_pending_input() {
        tokio::task::LocalSet::new().run_until(acp_recovery()).await;
    }

    async fn acp_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let socket = directory.path().join("proc.sock");
        let runtime = Runtime::open(&profile, socket.clone(), None).await.unwrap();
        let session = workspace_session(&runtime, workspace.path()).await;
        let error = runtime
            .call(
                &CallerPrincipal::human_root(),
                Syscall::Spawn {
                    session,
                    spec: SpawnRequest {
                        requirements: DriverRequirements {
                            blocks_native_subagents: true,
                            ..DriverRequirements::default()
                        },
                        ..acp_spec(2)
                    },
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ProcRpcError::Gate(GateError::NativeSubagentsUnverified)
        ));
        let target = spawn(&runtime, session, 2).await;
        wait_idle(&runtime, &target).await;
        call(
            &runtime,
            Syscall::Send {
                target: target.clone(),
                text: "hold".into(),
                mode: DeliveryMode::Queue,
            },
        )
        .await;
        let marker = workspace.path().join("prompt-received");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !marker.exists() {
                sleep(POLL).await;
            }
        })
        .await
        .unwrap();
        drop(runtime);
        std::fs::remove_file(&marker).unwrap();
        let reopened = Runtime::open(&profile, socket, None).await.unwrap();
        let SyscallReply::Process(proc) = call(
            &reopened,
            Syscall::Get {
                target: target.clone(),
            },
        )
        .await
        else {
            panic!("expected a Proc");
        };
        assert_eq!(proc.state, ProcState::Unknown);
        assert!(transcript(&reopened, &target, None).await.items.is_empty());
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn expired_acp_lease_stops_local_execution_without_fencing_other_sessions() {
        tokio::task::LocalSet::new()
            .run_until(acp_expired_lease())
            .await;
    }

    async fn acp_expired_lease() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let runtime = Runtime::open(&profile, directory.path().join("proc.sock"), None)
            .await
            .unwrap();
        let session = workspace_session(&runtime, workspace.path()).await;
        let target = spawn(&runtime, session, 2).await;
        wait_idle(&runtime, &target).await;
        call(
            &runtime,
            Syscall::Send {
                target: target.clone(),
                text: "hold".into(),
                mode: DeliveryMode::Queue,
            },
        )
        .await;
        let marker = workspace.path().join("prompt-received");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !marker.exists() {
                sleep(POLL).await;
            }
        })
        .await
        .unwrap();

        // The native lease clock advances independently of Tokio time.
        sleep(Duration::from_secs(31)).await;
        let request = Syscall::Get { target };
        let error = runtime
            .call(&CallerPrincipal::human_root(), request.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ProcRpcError::Store(octoii_storage::StoreError::EpochFenced(_))
        ));
        let SyscallReply::Process(proc) = call(&runtime, request).await else {
            panic!("expected a Proc");
        };
        assert_eq!(proc.state, ProcState::Unknown);
        assert_ne!(session, workspace_session(&runtime, workspace.path()).await);
    }

    #[tokio::test]
    async fn direct_native_providers_commit_normalized_transcripts() {
        tokio::task::LocalSet::new()
            .run_until(direct_round_trip())
            .await;
    }

    async fn direct_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let root = profile.directory().canonicalize().unwrap();
        let program = root.join("direct-provider");
        private_file(&program, DIRECT_AGENT, 0o700);
        let runtime = Runtime::open(&profile, root.join("proc.sock"), None)
            .await
            .unwrap();
        let session = workspace_session(&runtime, workspace.path()).await;
        for (name, provider) in [
            ("codex", DirectProvider::Codex),
            ("claude", DirectProvider::Claude),
        ] {
            let account = root.join("harness").join(name).join("test");
            let credentials = account.join("profile");
            std::fs::create_dir_all(&credentials).unwrap();
            for path in [&account, &credentials] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let config = serde_json::json!({"executable": program, "credential_files": ["auth"] });
            private_file(&account.join("instance.json"), &config.to_string(), 0o600);
            private_file(&credentials.join("auth"), "fixture credential only", 0o600);
            let SyscallReply::Spawned(proc) = call(
                &runtime,
                Syscall::Spawn {
                    session,
                    spec: SpawnRequest {
                        kind: ProcKind::Agent,
                        driver: DriverKind::Direct { provider },
                        access_mode: AccessMode::Full,
                        account_source: AccountSource::Isolated("test".into()),
                        ..SpawnRequest::default()
                    },
                },
            )
            .await
            else {
                panic!("expected a Direct Proc");
            };
            let target = proc.id.to_string().parse().unwrap();
            wait_idle(&runtime, &target).await;
            let mut live = runtime
                .open_transcript(&CallerPrincipal::human_root(), proc.instance(), None)
                .await
                .unwrap();
            call(
                &runtime,
                Syscall::Send {
                    target: target.clone(),
                    text: "fixture request".into(),
                    mode: DeliveryMode::Queue,
                },
            )
            .await;
            expect_live_message(&runtime, &mut live, "native output").await;
            wait_idle(&runtime, &target).await;
            let page = transcript(&runtime, &target, None).await;
            assert_eq!(committed_items(&runtime, &mut live, 2).await, page.items);
            assert!(
                matches!(&page.items[0].1.content, TranscriptContent::Message { markdown, .. } if markdown == "native output")
            );
            assert_eq!(page.items.len(), 2);
        }
    }

    fn private_file(path: &Path, text: &str, mode: u32) {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[tokio::test]
    async fn builtin_rewind_changes_only_the_selected_proc_context() {
        tokio::task::LocalSet::new()
            .run_until(builtin_round_trip())
            .await;
    }

    async fn builtin_round_trip() {
        use octoii_ai::{
            drivers,
            models::{Host, Models, Provider},
        };
        use octoii_core::llm::{Credential, CredentialStore, Credentials, MockTransport};
        use std::sync::Arc;

        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
        let catalogue = octoii_ai::catalogue::bundled();
        let model = catalogue
            .iter()
            .find(|model| model.provider == "openai")
            .unwrap()
            .reference();
        let credentials = Arc::new(CredentialStore::default());
        credentials
            .keep(
                "openai",
                &Credential::ApiKey {
                    api_key: "fixture".into(),
                },
            )
            .unwrap();
        let transport = Arc::new(MockTransport::default());
        let tool_call = serde_json::json!({
            "type": "function_call",
            "id": "tool",
            "call_id": "lookup-session",
            "name": "execute",
            "arguments": serde_json::json!({"code": "return (await tools.session.list()).Sessions.length;"}).to_string(),
        });
        transport.responses.lock().unwrap().push_back(vec![
            bytes::Bytes::from(format!("data: {}\n\ndata: {}\n\ndata: {}\n\n",
                serde_json::json!({"type": "response.output_item.added", "output_index": 0, "item": tool_call}),
                serde_json::json!({"type": "response.output_item.done", "output_index": 0, "item": tool_call}),
                serde_json::json!({"type": "response.completed", "response": {"id": "turn-with-tool", "status": "completed", "output": [tool_call]}})
            )),
        ]);
        for answer in [
            "first answer",
            "second answer",
            "sibling answer",
            "after rewind",
            "sibling follow-up",
        ] {
            let message = serde_json::json!({
                "type":"message","id":"message","role":"assistant","content":[{"type":"output_text","text":answer}]
            });
            let frames = [
                serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"message","role":"assistant","content":[]}}),
                serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":answer}),
                serde_json::json!({"type":"response.output_item.done","output_index":0,"item":message}),
                serde_json::json!({"type":"response.completed","response":{"id":"reply","status":"completed","output":[message],"usage":{"input_tokens":100,"output_tokens":10}}}),
            ].into_iter().map(|frame| bytes::Bytes::from(format!("data: {frame}\n\n"))).collect();
            transport.responses.lock().unwrap().push_back(frames);
        }
        let models = Models::new(
            Host {
                credentials,
                transport: transport.clone(),
                new_id: Arc::new(|| "fixture".into()),
                clock: Arc::new(|| 1000),
            },
            vec![Provider::of(Arc::new(drivers::OPENAI))],
            catalogue,
        );
        let runtime = Runtime::open(
            &profile,
            directory.path().join("proc.sock"),
            Some((Arc::new(models), model)),
        )
        .await
        .unwrap();
        let session = workspace_session(&runtime, workspace.path()).await;
        let first = spawn_builtin(&runtime, session).await;
        let sibling = spawn_builtin(&runtime, session).await;
        let first_instance = proc_record(&runtime, &first).await.instance();
        let mut live = runtime
            .open_transcript(&CallerPrincipal::human_root(), first_instance, None)
            .await
            .unwrap();
        call(
            &runtime,
            Syscall::Send {
                target: first.clone(),
                text: "fixture prompt".into(),
                mode: DeliveryMode::Queue,
            },
        )
        .await;
        let mut projection = expect_live_message(&runtime, &mut live, "first answer").await;
        wait_idle(&runtime, &first).await;
        let page = transcript(&runtime, &first, None).await;
        assert_eq!(
            committed_items(&runtime, &mut live, page.items.len()).await,
            page.items
        );
        for (source_seq, item) in page.items.iter().cloned() {
            projection.apply_committed(
                TranscriptPosition {
                    source_seq,
                    item_offset: 0,
                },
                item,
            );
        }
        assert_eq!(
            projection.into_items().collect::<Vec<_>>(),
            page.items
                .iter()
                .map(|(_, item)| item.clone())
                .collect::<Vec<_>>()
        );
        let checkpoint = page.items.last().unwrap().0;
        send_builtin(&runtime, &first).await;
        send_builtin(&runtime, &sibling).await;
        let sibling_before = transcript(&runtime, &sibling, None).await;
        assert_eq!(
            call(
                &runtime,
                Syscall::RewindBuiltin {
                    target: first.clone(),
                    checkpoint
                }
            )
            .await,
            SyscallReply::Ack
        );
        assert_eq!(transcript(&runtime, &sibling, None).await, sibling_before);
        send_builtin(&runtime, &first).await;
        send_builtin(&runtime, &sibling).await;
        let requests = transport.requests.lock().unwrap();
        let tool_result = std::str::from_utf8(requests[1].body()).unwrap();
        assert!(tool_result.contains("lookup-session"));
        assert!(tool_result.contains("function_call_output"));
        let after_rewind = std::str::from_utf8(requests[4].body()).unwrap();
        let sibling_follow_up = std::str::from_utf8(requests[5].body()).unwrap();
        assert!(after_rewind.contains("first answer"));
        assert!(!after_rewind.contains("second answer"));
        assert!(sibling_follow_up.contains("sibling answer"));
    }

    async fn spawn_builtin(runtime: &Runtime, session: SessionId) -> ProcRef {
        let SyscallReply::Spawned(proc) = call(
            runtime,
            Syscall::Spawn {
                session,
                spec: SpawnRequest {
                    kind: ProcKind::Agent,
                    driver: DriverKind::Builtin,
                    requirements: DriverRequirements {
                        blocks_native_subagents: true,
                        ..Default::default()
                    },
                    ..SpawnRequest::default()
                },
            },
        )
        .await
        else {
            panic!("expected a Builtin Proc");
        };
        let target = proc.id.to_string().parse().unwrap();
        wait_idle(runtime, &target).await;
        target
    }

    async fn send_builtin(runtime: &Runtime, target: &ProcRef) {
        call(
            runtime,
            Syscall::Send {
                target: target.clone(),
                text: "fixture prompt".into(),
                mode: DeliveryMode::Queue,
            },
        )
        .await;
        wait_idle(runtime, target).await;
    }
}
