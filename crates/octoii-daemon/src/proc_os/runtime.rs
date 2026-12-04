use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use octoii_client::proc_os::{
    CredentialKey, ProcCredential, ProcRpcError, load_credential, persist_credential,
};
use octoii_client::ui_os::{
    AnchoredDraft, ControlledArtifact, PaneRef, UiError, WorkbenchSnapshot,
};
use octoii_core::proc_kernel::{
    AccountSource, AgentProfile, CallerPrincipal, Cascade, DeliveryMode, DriverAdmission,
    ExecutorEntrance, ForkDestination, GateError, HostId, Kernel, KernelSnapshot, LocalProcState,
    Operation, ProcClaims, ProcId, ProcInstance, ProcKind, ProcRecord, ProcRef, ProcState,
    ProcToken, PtySize, ScheduleRequest, SessionId, SessionRecord, SpawnRequest, Syscall,
    SyscallReply, TerminalKey, ViewerId, ViewerRole, WorkspaceId, WorkspaceRegistration,
};
use octoii_term::{
    ControlPrincipal, HolderAuthToken, InjectorPrincipal, KeyInput, LaunchError, TermError,
    TermHandle, TermId, TermManager, TermState, TerminalAttachment as PtyAttachment,
};
use siphon::durable::Clock as _;
use siphon_tokio::TokioClock;
use tokio::{
    sync::{Mutex, watch},
    time::sleep,
};

use super::{
    pty,
    store::{LocalBinding, ProcCredentialRecord, ProcStore, host_error},
    terminal,
};

type Result<T> = std::result::Result<T, ProcRpcError>;
const TOKEN_TTL_MS: u64 = 60 * 60 * 1000;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(100);

pub(super) struct Runtime {
    state: Mutex<State>,
    clock: TokioClock,
    host_secret: HolderAuthToken,
    socket: PathBuf,
    active_terminal: watch::Sender<Option<ActiveTerminal>>,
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
    store: ProcStore,
    pty: pty::PtyDriver,
    terms: BTreeMap<ProcInstance, HeldTerminal>,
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
}

pub(super) struct Attached {
    pub(super) reply: octoii_core::proc_kernel::TerminalAttachment,
    pub(super) terminal: PtyAttachment,
    pub(super) handle: TermHandle,
    pub(super) principal: CallerPrincipal,
    pub(super) operation: Operation,
}

impl Runtime {
    pub(super) async fn open(profile: &crate::LocalProfile, socket: PathBuf) -> Result<Self> {
        let directory = profile.directory().canonicalize().map_err(host_error)?;
        let host = HostId(profile.device_id().0);
        let store = ProcStore::open(&directory, host, HostId(profile.authority_id().0)).await?;
        let kernel = store.load_kernel(host).await?;
        let pty = pty::PtyDriver::new(&directory).map_err(host_error)?;
        let clock = profile.clock();
        let mut state = State {
            kernel,
            profile_root: directory.clone(),
            store,
            pty,
            terms: BTreeMap::new(),
            bearers: BTreeMap::new(),
            viewers: BTreeMap::new(),
            next_viewer: 1,
            read_only: false,
        };
        state.recover(clock.now_ms()).await?;
        Ok(Self {
            state: Mutex::new(state),
            clock,
            host_secret: host_secret(&directory)?,
            socket,
            active_terminal: watch::channel(None).0,
        })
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

    pub(super) async fn workbench_snapshot(&self) -> WorkbenchSnapshot {
        let state = self.state.lock().await;
        WorkbenchSnapshot {
            sessions: state.kernel.sessions().cloned().collect(),
            processes: state.kernel.processes().cloned().collect(),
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

    pub(super) async fn open_artifact(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        artifact_id: &str,
    ) -> std::result::Result<ControlledArtifact, UiError> {
        let state = self.state.lock().await;
        state
            .kernel
            .authorize(principal, Operation::UiOpen(session), self.now())?;
        state
            .kernel
            .authorize(principal, Operation::ReadArtifact(session), self.now())?;
        state
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        state
            .store
            .controlled_artifact(session, artifact_id)
            .await
            .map_err(ui_error)?
            .ok_or(UiError::UnknownArtifact)
    }

    pub(super) async fn follow_artifact(
        &self,
        active: ActiveTerminal,
    ) -> std::result::Result<ControlledArtifact, UiError> {
        let state = self.state.lock().await;
        let record = state.kernel.proc(active.owner)?;
        state
            .store
            .controlled_artifact(record.session_id, &record.id.to_string())
            .await
            .map_err(ui_error)?
            .ok_or(UiError::UnknownArtifact)
    }

    pub(super) async fn send_anchored_draft(
        &self,
        draft: AnchoredDraft,
    ) -> std::result::Result<(), UiError> {
        let instance = draft.owner();
        let handle = {
            let state = self.state.lock().await;
            let record = state
                .kernel
                .proc(instance)
                .map_err(|_| UiError::DraftTargetUnavailable)?;
            if record.session_id != draft.session_id || !record.state.accepts_input() {
                return Err(UiError::DraftTargetUnavailable);
            }
            state.kernel.authorize(
                &CallerPrincipal::human_root(),
                Operation::SendProc(instance),
                self.now(),
            )?;
            let artifact = state
                .store
                .controlled_artifact(draft.session_id, &draft.artifact_id)
                .await
                .map_err(ui_error)?
                .ok_or(UiError::UnknownArtifact)?;
            let expected =
                AnchoredDraft::cite(&artifact, draft.range).ok_or(UiError::UnknownArtifact)?;
            if expected.owner() != instance
                || expected.excerpt != draft.excerpt
                || !state
                    .store
                    .verifies_cursor(draft.session_id, &draft.source_cursor)
                    .await
                    .map_err(ui_error)?
            {
                return Err(UiError::PaneChanged);
            }
            state
                .handle(instance)
                .map_err(|_| UiError::DraftTargetUnavailable)?
        };
        match deliver(&handle, &draft.excerpt).await.map_err(ui_error)? {
            octoii_core::proc_kernel::SendReceipt::Written => Ok(()),
            _ => Err(UiError::DraftTargetUnavailable),
        }
    }

    pub(super) async fn capture_workspace(
        &self,
        principal: &CallerPrincipal,
        pane: &PaneRef,
    ) -> std::result::Result<Option<WorkspaceRegistration>, UiError> {
        let state = self.state.lock().await;
        state.kernel.authorize(
            principal,
            Operation::ReadArtifact(pane.session_id),
            self.now(),
        )?;
        state
            .kernel
            .authorize(principal, Operation::UiShot(pane.session_id), self.now())?;
        let proc = state.kernel.proc(pane.owner)?;
        if proc.session_id != pane.session_id {
            return Err(UiError::PaneChanged);
        }
        Ok(principal
            .is_human()
            .then(|| {
                state
                    .kernel
                    .session(pane.session_id)
                    .and_then(|session| state.kernel.workspace(session.workspace))
                    .cloned()
            })
            .flatten())
    }

    pub(super) async fn dispatch(
        &self,
        credential: ProcCredential,
        syscall: Syscall,
    ) -> Result<Dispatch> {
        let principal = self.principal(credential).await?;
        if let Syscall::Attach { target, role } = syscall {
            return self
                .attach(principal, &target, role)
                .await
                .map(Dispatch::Attached);
        }
        self.call(&principal, syscall).await.map(Dispatch::Reply)
    }

    async fn call(&self, principal: &CallerPrincipal, syscall: Syscall) -> Result<SyscallReply> {
        match syscall {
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
        let (_, handle) = self.target(principal, target, Operation::SendProc).await?;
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
        let mut state = self.state.lock().await;
        let instance = state.resolve(principal, target, Operation::ReadProc, self.now())?;
        let screen = state.handle(instance)?.read_screen(history_lines.min(512));
        state.checkpoint(instance)?;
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
        let (instance, viewer, operation, handle) = {
            let mut state = self.state.lock().await;
            let authorize = match role {
                ViewerRole::Observer => Operation::ReadProc,
                ViewerRole::Controller => Operation::ControlProc,
            };
            let instance = state.resolve(&principal, target, authorize, self.now())?;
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
                .and_then(|()| state.checkpoint(instance))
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
        let ids: Vec<_> = state.terms.keys().copied().collect();
        for instance in ids {
            if let Err(error) = state.refresh(instance, now_ms).await {
                tracing::warn!(%error, "failed to reconcile native Proc");
                break;
            }
            if let Err(error) = state.checkpoint(instance) {
                tracing::warn!(%error, "failed to save native Proc checkpoint");
                break;
            }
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
        let instance = self
            .kernel
            .resolve(target)
            .map_err(|error| {
                if principal.is_human() {
                    error
                } else {
                    GateError::Unauthorized
                }
            })?
            .instance();
        self.kernel
            .authorize(principal, operation(instance), now_ms)?;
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
            Syscall::WorkspaceRegister { path } => self.register(principal, &path, now_ms),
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
            Syscall::Kill { target, cascade } => {
                self.stop(principal, &target, cascade, now_ms).await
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
                let instance = self.kernel.resolve(&target)?.instance();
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
                    ScheduleRequest::Wake { target, .. } => Operation::Wake(target),
                    ScheduleRequest::Independent { session, .. } => {
                        Operation::CreateExecutor(ExecutorEntrance::IndependentSchedule(session))
                    }
                };
                self.unsupported(principal, operation, now_ms)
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
            "this executor operation is not available in the native Pty slice".into(),
        )
        .into())
    }

    fn register(
        &mut self,
        principal: &CallerPrincipal,
        path: &Path,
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
            if existing.identity != identity {
                return Err(GateError::StaleWorkspace.into());
            }
            return Ok(SyscallReply::Workspace(existing.clone()));
        }
        let row = WorkspaceRegistration {
            id: WorkspaceId(rand::random()),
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
        self.kernel.authorize(
            principal,
            Operation::CreateExecutor(entry.entrance()),
            now_ms,
        )?;
        let (spec, offered) = super::profiles::prepare(spec)?;
        let mut admission = DriverAdmission::native_pty();
        admission.account_authorized = matches!(spec.account_source, AccountSource::Default);
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        let proc_id = ProcId(rand::random());
        let new_session = match &entry {
            Start::Fork(destination) => Some(destination.session.clone()),
            Start::Existing(_) => None,
        };
        let staged = match entry {
            Start::Existing(entrance) => {
                next.begin_execution(principal, entrance, spec, admission, proc_id, now_ms)?
            }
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
        let mut launch = pty::spawn_spec(
            &request.program,
            &request.args,
            registered,
            request.initial_pty_size,
            &request.env_overrides,
        )
        .map_err(host_error)?;
        let record = next.proc(instance)?.clone();
        launch
            .env
            .insert("OCTOII_PROC_ID".into(), record.id.to_string().into());
        launch
            .env
            .insert("OCTOII_SESSION_ID".into(), session.to_string().into());
        let credential = make_injection(
            principal,
            &record,
            &request,
            offered,
            socket,
            now_ms,
            &mut launch,
        )?;
        if let Some(session) = new_session
            && let Err(error) = self.store.write_session(&session).await
        {
            self.read_only = true;
            return Err(error);
        }
        self.publish(&old, next).await?;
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
        let id = match manager.spawn(launch).await {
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
        terminal.checkpoint(&self.store, Checkpoint::Force)?;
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
        self.publish(&old, next).await?;
        let mut stopped = Vec::new();
        for instance in accepted {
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
        let record = self.kernel.proc(instance)?;
        if !record.state.is_terminal()
            && let Some(term) = self.terms.get(&instance)
            && let Some(status) = terminal::process_state(term.handle.info().state)
        {
            self.transition(instance, status, now_ms).await?;
        }
        Ok(())
    }

    fn checkpoint(&mut self, instance: ProcInstance) -> Result<()> {
        if let Some(terminal) = self.terms.get_mut(&instance) {
            terminal.checkpoint(&self.store, Checkpoint::Changed)?;
        }
        Ok(())
    }

    async fn recover(&mut self, now_ms: u64) -> Result<()> {
        let records: Vec<_> = self.kernel.processes().cloned().collect();
        let mut groups = BTreeMap::<u64, Vec<(ProcRecord, LocalBinding)>>::new();
        for record in records {
            let instance = record.instance();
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
}

impl Start {
    fn entrance(&self) -> ExecutorEntrance {
        match self {
            Self::Existing(entrance) => *entrance,
            Self::Fork(destination) => ExecutorEntrance::Fork(destination.source),
        }
    }
}

enum Checkpoint {
    Changed,
    Force,
}

impl HeldTerminal {
    fn checkpoint(&mut self, store: &ProcStore, mode: Checkpoint) -> Result<()> {
        let info = self.handle.info();
        let position = (info.raw_offset, info.layout_epoch);
        if matches!(mode, Checkpoint::Changed) && self.checkpoint_position == Some(position) {
            return Ok(());
        }
        let binding = LocalBinding {
            state: self.binding.clone(),
            pgid: self.pgid,
            credential: self.credential.clone(),
            parser: self.handle.checkpoint(),
        };
        store.write_binding(&binding)?;
        self.checkpoint_position = Some(position);
        Ok(())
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
