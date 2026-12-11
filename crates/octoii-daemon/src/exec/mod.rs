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
        TerminalAttachmentId, TerminalKey, TerminalRole, TerminalSurface, WaitMode, WorkspaceId,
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
    peer_mesh::peer_management::PeerManager,
    store::{
        LocalBinding, PendingDispatch, ProcCredentialRecord, StateStore, StoreActor, host_error,
    },
};
mod local_state;
pub(crate) use local_state::LocalProcState;
pub(crate) mod approval_commands;
pub(crate) mod bearers;
use bearers::{Bearers, Lookup as BearerLookup, PendingBearerRegistration};
pub(crate) mod artifacts;
pub(crate) use artifacts::FETCH_TAG;
mod attachments;
pub(crate) mod command_dispatch;
pub(crate) mod drivers;
mod handles;
mod health;
mod idle;
mod interactions;
mod mailbox;
mod maintenance;
mod operations;
mod orchestration;
mod overview;
pub(crate) mod policy;
mod pty_snapshots;
mod recovery;
mod run;
mod session_search;
mod sidecar;
mod slots;
mod spawn;
mod state;
mod terminal_activity;
mod wake;
use drivers::{profiles, pty, remote_receiver, terminal};

use {
    self::drivers::StructuredProc,
    octoii_core::{NoticeKind, SendReceipt},
};

pub(crate) type Result<T> = std::result::Result<T, DaemonError>;
mod codemode;
mod delivery;
mod dispatch;
mod exec_exits;
mod relocate_workspace;
mod ring0_syscalls;
pub(crate) mod tool_gateway;
mod tool_registry;
use tool_gateway::ToolGateway;
const TOKEN_TTL_MS: u64 = 60 * 60 * 1000;
pub(crate) const BEARER_ACTIVATION_MS: u64 = 15_000;
const ATTACH_TIMEOUT: Duration = Duration::from_secs(8);

pub(crate) struct ProcManager {
    pub(crate) kernel: crate::kernel_auth::KernelAuth,
    bearers: Bearers,
    pub(crate) store: StoreActor,
    pub(crate) state: ExecContext,
    active_local_procs: Arc<AtomicUsize>,
    pub(crate) clock: HostClock,
    host_secret: HolderAuthToken,
    pub(crate) operator_signer: ed25519_dalek::SigningKey,
    pub(crate) peers: PeerManager,
    pub(crate) mcp: crate::mcp::McpTransport,
    code_mode: codemode::CodeModeRuns,
    pub(crate) socket: PathBuf,
    pub(crate) release_restart: watch::Sender<()>,
    pub(crate) release_install: Mutex<()>,
    pub(crate) exec_endpoint: Option<crate::peer_mesh::transport::ExecEndpoint>,
    pub(crate) started_ms: u64,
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

#[derive(Clone)]
pub(crate) struct ExecContext(Rc<ExecFields>);

impl Deref for ExecContext {
    type Target = ExecFields;

    fn deref(&self) -> &ExecFields {
        &self.0
    }
}

pub(crate) struct ExecFields {
    pub(crate) kernel: crate::kernel_auth::KernelAuth,
    pub(crate) config: crate::config::ConfigLoader,
    mcp: crate::mcp::McpTransport,
    tool_commands: slots::Value<Option<command_dispatch::CommandSender>>,
    pub(crate) host_directory: slots::Value<crate::peer_mesh::transport::HostDirectory>,
    pub(crate) mesh_endpoint: slots::Value<Option<crate::peer_mesh::transport::ExecEndpoint>>,
    pub(crate) peer_grants: crate::peer_mesh::transport::grants::ExecPeerGrants,
    pub(crate) profile_root: PathBuf,
    pub(crate) automation: crate::automation::AutomationService,
    pub(crate) models: Option<(Arc<Models>, String)>,
    pub(crate) store: StoreActor,
    pub(crate) pty: Rc<Mutex<pty::PtyDriver>>,
    pub(crate) executions: handles::ExecutionTable,
    terminal_activity: terminal_activity::ActivityHub,
    pub(crate) index: EntryIndex,
    delivery: delivery::DeliveryPoll,
    exec_receivers: remote_receiver::ExecReceivers,
    exec_exits: Rc<Mutex<exec_exits::ExecExits>>,
    pub(crate) receiver_workspaces: remote_receiver::ReceiverWorkspaces,
    pub(crate) tool_socket: PathBuf,
    pub(crate) clock: HostClock,

    pub(crate) worktrees: crate::worktree::WorktreeService,
    idle_since: slots::Map<ProcInstance, u64>,
    mailbox_notices: slots::Map<ProcId, [u8; 32]>,
    mailbox_parent_messages: slots::Map<ProcInstance, DispatchId>,
    entry_sources: EventHub,
    pub(crate) bearers: Bearers,
    terminal_attachments: slots::Map<(ProcInstance, u64), AttachmentGrant>,
    remote_terminals:
        slots::Map<(ProcInstance, u64), Weak<drivers::remote_terminal::RemoteTerminal>>,
    next_attachment: Rc<std::cell::Cell<u64>>,
    active_local_procs: Arc<AtomicUsize>,
    pub(crate) session_health: crate::kernel_auth::health::SessionHealthTable,
    pub(crate) workspace_pending: crate::kernel_auth::WorkspaceFence,
    local_stops: slots::Set<ProcInstance>,
    pub(crate) local_outcomes: slots::Map<ProcInstance, health::LocalOutcome>,
    interrupted: slots::Set<ProcInstance>,
    interactions: interactions::Interactions,
    pub(crate) ring0: crate::ring0::Ring0Runtime,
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
struct AttachmentGrant {
    principal: CallerPrincipal,
    generation: u64,
    binding: LocalProcState,
    writable: bool,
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

    pub(crate) async fn open_with_store(
        profile: &crate::LocalProfile,
        socket: PathBuf,
        models: Option<(Arc<Models>, String)>,
        store: StoreActor,
    ) -> Result<Self> {
        let managed_mcp = crate::mcp::managed_declaration(
            std::env::current_exe().ok().as_deref(),
            std::env::var_os("OCTOII_BROWSER_BIN")
                .as_deref()
                .map(std::path::Path::new),
        );
        Self::open_with_sidecar(profile, socket, models, store, managed_mcp).await
    }

    pub(crate) async fn open_with_sidecar(
        profile: &crate::LocalProfile,
        socket: PathBuf,
        models: Option<(Arc<Models>, String)>,
        store: StoreActor,
        managed_mcp: Option<octoii_protocol::config::McpServer>,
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
        let automation = crate::automation::AutomationService::start().map_err(host_error)?;
        let exec_exits =
            exec_exits::ExecExits::open(&directory, profile.device_signer()).map_err(host_error)?;
        let clock = profile.clock();
        let active_local_procs = Arc::new(AtomicUsize::new(0));
        let bearers = Bearers::default();
        let profile_identity =
            crate::platform::workspace::workspace_identity(&directory).map_err(host_error)?;
        let config =
            crate::config::ConfigLoader::new(directory.clone(), profile_identity, managed_mcp);
        // Keep control-plane review and repair available when startup configuration is invalid.
        let _ = config.reload_profile().await;
        let mcp = crate::mcp::McpTransport::new(profile);
        let state = ExecContext(Rc::new(ExecFields {
            kernel: kernel.clone(),
            config,
            mcp: mcp.clone(),
            tool_commands: Default::default(),
            profile_root: directory.clone(),
            automation,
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
            mailbox_notices: Default::default(),
            mailbox_parent_messages: Default::default(),
            entry_sources: EventHub::default(),
            bearers: bearers.clone(),
            terminal_attachments: Default::default(),
            remote_terminals: Default::default(),
            // A recovered Proc can keep its generation across daemon restarts.
            next_attachment: Rc::new(std::cell::Cell::new((rand::random::<u64>() >> 1) + 1)),
            active_local_procs: active_local_procs.clone(),
            session_health: crate::kernel_auth::health::SessionHealthTable::new(
                profile.device_id().to_ed25519_bytes(),
            ),
            workspace_pending: Default::default(),
            local_stops: Default::default(),
            local_outcomes: Default::default(),
            interrupted: Default::default(),
            interactions: Default::default(),
            ring0: crate::ring0::Ring0Runtime::new(),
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
            clock,
            host_secret: host_secret(CredentialKey::host(&directory), credentials.as_ref())?,
            operator_signer: profile.device_signer(),
            peers: PeerManager::new(profile),
            mcp,
            code_mode: Default::default(),
            socket,
            release_restart: watch::channel(()).0,
            release_install: Mutex::new(()),
            exec_endpoint: None,
            started_ms: profile.clock().now_ms(),
        })
    }

    pub(crate) fn exec_endpoint(&self) -> Option<&crate::peer_mesh::transport::ExecEndpoint> {
        self.exec_endpoint.as_ref()
    }

    pub(crate) async fn tool_gateway(&self, principal: CallerPrincipal) -> ToolGateway {
        ToolGateway::new(self.state.tool_commands.get(), principal)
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

    pub(crate) async fn open_entries(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        after: Option<u64>,
    ) -> Result<EntryTail> {
        self.state
            .check_proc_policy(
                principal,
                target,
                Operation::ReadProc(target),
                "proc.read",
                &[],
            )
            .await?;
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

    async fn proc_model(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelInfo>> {
        if !principal.is_human() {
            return Err(DaemonError::Unauthorized);
        }
        let state = self.state.clone();
        let operation = if selection.is_some() {
            Operation::ConfigureProc(target)
        } else {
            Operation::ReadProc(target)
        };
        state.kernel.authorize(principal, operation, self.now())?;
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
            state.ensure_session_writer(record.session_id)?;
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

    async fn cancel_turn(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        dispatch: DispatchId,
    ) -> Result<SyscallReply> {
        if !principal.is_human() {
            return Err(DaemonError::Unauthorized);
        }
        let state = self.state.clone();
        state.ensure_writer()?;
        state.authorize_composer(principal, target, Operation::KillProc, self.now())?;
        state
            .check_proc_policy(
                principal,
                target,
                Operation::KillProc(target),
                "proc.cancel",
                &[],
            )
            .await?;
        state.ensure_writer()?;
        state.authorize_composer(principal, target, Operation::KillProc, self.now())?;
        let record = state.kernel.proc(target)?;
        state.ensure_session_writer(record.session_id)?;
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

    pub(crate) fn resolve_terminal_target(
        &self,
        principal: &CallerPrincipal,
        target: &ProcTarget,
    ) -> Result<ProcInstance> {
        let state = self.state.clone();
        match target {
            ProcTarget::Ref(reference) => {
                state.resolve(principal, reference, Operation::ReadProc, self.now())
            }
            ProcTarget::Exact(target) => {
                state
                    .kernel
                    .authorize(principal, Operation::ReadProc(*target), self.now())?;
                state.kernel.proc(*target)?;
                Ok(*target)
            }
        }
    }

    fn terminal_control(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        session: SessionId,
        id: TerminalAttachmentId,
        generation: u64,
    ) -> Result<TermHandle> {
        let state = self.state.clone();
        state
            .kernel
            .authorize(principal, Operation::ControlProc(target), self.now())?;
        let handle = state.terminal_attachment(principal, target, session, id, generation)?;
        state.ensure_session_writer(session)?;
        if matches!(state.kernel.proc(target)?.state, ProcState::Waiting { .. }) {
            return Err(GateError::InvalidTransition.into());
        }
        Ok(handle)
    }

    pub(crate) async fn attach(
        &self,
        principal: CallerPrincipal,
        target: ProcInstance,
        role: TerminalRole,
    ) -> Result<Attached> {
        let state = self.state.clone();
        let operation = match role {
            TerminalRole::Observer => Operation::ReadProc(target),
            TerminalRole::Controller => Operation::ControlProc(target),
        };
        state.kernel.authorize(&principal, operation, self.now())?;
        let session = state.kernel.proc(target)?.session_id;
        if role == TerminalRole::Controller {
            state.ensure_session_writer(session)?;
        }
        let held = state
            .executions
            .terminal(target)
            .ok_or_else(|| GateError::Driver("this Proc has no live terminal binding".into()))?;
        let id = state.allocate_attachment()?;
        let terminal = tokio::time::timeout(
            ATTACH_TIMEOUT,
            terminal::PtyTerminal(&held.handle).attach(id, role),
        )
        .await
        .map_err(host_error)?
        .map_err(host_error)?;
        let authorize = || -> Result<()> {
            state.kernel.authorize(&principal, operation, self.now())?;
            if state.kernel.proc(target)?.session_id != session
                || state
                    .executions
                    .terminal(target)
                    .is_none_or(|current| current.binding != held.binding)
            {
                return Err(GateError::StaleInstance.into());
            }
            if role == TerminalRole::Controller {
                state.ensure_session_writer(session)?;
            }
            Ok(())
        };
        if let Err(error) = authorize() {
            let _ = terminal::PtyTerminal(&held.handle)
                .detach(id, terminal.attachment_gen)
                .await;
            return Err(error);
        }
        state.terminal_attachments.insert(
            (target, id.0),
            AttachmentGrant {
                principal: principal.clone(),
                generation: terminal.attachment_gen,
                binding: held.binding,
                writable: role == TerminalRole::Controller,
            },
        );
        let reply = octoii_core::TerminalAttachment {
            target,
            session,
            attachment_id: id,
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
            handle: held.handle,
            principal,
            operation,
        })
    }

    pub(crate) fn can_stream(&self, attached: &Attached) -> bool {
        let state = self.state.clone();
        let reply = &attached.reply;
        state
            .kernel
            .authorize(&attached.principal, attached.operation, self.now())
            .is_ok()
            && state
                .terminal_attachment(
                    &attached.principal,
                    reply.target,
                    reply.session,
                    reply.attachment_id,
                    reply.attachment_gen,
                )
                .is_ok()
    }

    pub(crate) async fn release_attachment(&self, attached: &Attached) {
        let state = self.state.clone();
        let reply = &attached.reply;
        let key = (reply.target, reply.attachment_id.0);
        if state.terminal_attachments.get(&key).is_some_and(|grant| {
            grant.generation == reply.attachment_gen && grant.principal == attached.principal
        }) {
            state.terminal_attachments.remove(&key);
        }
        self.release_ring0_size_and_sync(reply.target, reply.attachment_id, &attached.handle)
            .await;
        let _ = terminal::PtyTerminal(&attached.handle)
            .detach(reply.attachment_id, reply.attachment_gen)
            .await;
    }

    async fn detach(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        session: SessionId,
        id: TerminalAttachmentId,
        generation: u64,
    ) -> Result<()> {
        let state = self.state.clone();
        let handle = state.terminal_attachment(principal, target, session, id, generation)?;
        state.terminal_attachments.remove(&(target, id.0));
        self.release_ring0_size_and_sync(target, id, &handle).await;
        terminal::PtyTerminal(&handle)
            .detach(id, generation)
            .await
            .map_err(host_error)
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

pub(crate) enum Start {
    Existing(ExecutorEntrance),
    Orchestration {
        session: SessionId,
        driver: Option<DriverKind>,
        model: Option<String>,
        source: Option<ProcInstance>,
        brief: octoii_protocol::orchestration::Brief,
        accepted: tokio::sync::oneshot::Sender<ProcRecord>,
    },
    Fork(ForkDestination),
    SpawnWithPtySnapshots(SessionId),
    DeclaredSchedule {
        session: SessionId,
        binding: crate::store::DeclaredSchedule,
        proc_id: ProcId,
    },
}

impl Start {
    fn entrance(&self) -> ExecutorEntrance {
        match self {
            Self::Existing(entrance) => *entrance,
            Self::Fork(destination) => ExecutorEntrance::Fork(destination.source),
            Self::SpawnWithPtySnapshots(session) | Self::Orchestration { session, .. } => {
                ExecutorEntrance::Spawn(*session)
            }
            Self::DeclaredSchedule { session, .. } => {
                ExecutorEntrance::IndependentSchedule(*session)
            }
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

impl ExecContext {
    async fn load_agent_context(
        &self,
        request: &SpawnRequest,
        workspace: &WorkspaceRegistration,
    ) -> Result<octoii_storage::AgentContext> {
        if request.kind != ProcKind::Agent {
            return Ok(octoii_storage::AgentContext::default());
        }
        let mut role = request
            .resolved_role
            .as_ref()
            .map_or("", |role| role.prompt.as_str());
        let load_skills = request.skill_prompt == octoii_core::SkillPrompt::Default;
        let profile = self.profile_root.clone();
        let workspace = workspace.clone();
        let (mut instructions, startup_context) = tokio::task::spawn_blocking(move || {
            let instructions = if load_skills {
                crate::synced_home::skill_prompt(&profile, &workspace)?
            } else {
                String::new()
            };
            let startup_context = crate::synced_home::load_startup_context(&profile)?;
            Ok::<_, io::Error>((instructions, startup_context))
        })
        .await
        .map_err(host_error)?
        .map_err(host_error)?;
        // Preserve the role when a PTY would exceed the single-variable size limit.
        if matches!(request.driver, DriverKind::Pty { .. }) {
            let room = 127 * 1024 - startup_context.len();
            if instructions.len() + role.len() > room {
                instructions.clear();
            }
            if !startup_context.is_empty() {
                role = &role[..role.floor_char_boundary(role.len().min(room))];
            }
        }
        if !role.is_empty() {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(role);
        }
        Ok(octoii_storage::AgentContext {
            instructions,
            startup_context,
        })
    }
}

fn make_injection(
    principal: &CallerPrincipal,
    record: &ProcRecord,
    request: &SpawnRequest,
    socket: &Path,
    now_ms: u64,
    launch: &mut octoii_term::TermSpawnSpec,
    context: &str,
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
    let prompt = [skill.as_deref(), (!context.is_empty()).then_some(context)]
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

pub(crate) fn digest(token: &ProcToken) -> [u8; 32] {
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
