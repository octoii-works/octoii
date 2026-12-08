use std::{
    collections::BTreeMap,
    io,
    num::NonZeroUsize,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};

use octoii_core::{
    AccessMode, DriverKind, Gate, HostId, ProcIsolation, ProcState, WorkspaceId,
    WorkspaceRegistration,
};
use octoii_e2ee::{DeviceId, ScopeId};
use octoii_exec_proto::{
    approval::ApprovalGate,
    frame::{
        LaunchMode, ManagedState, OutputStream, RemoteError, RemoteFrame, RemoteRequest,
        RemoteResponse, managed_action_digest,
    },
    local::LocalManagedExecutor,
    managed::{
        AuthenticatedExecSession, ManagedExecConfig, ManagedExecServer, RemoteExecConnection,
        StartAuthorization,
    },
};
use octoii_sandbox::{PathPolicy, PlatformSandbox};

use crate::{
    peer_mesh::protocol::{ExecProtocolError, ExecRequest, ExecTarget, OriginFence},
    peer_mesh::transport::ExecConnection,
    store::{ExecOrigin, ExecReplicasHandle, dispatch_log::DispatchLog, files},
};

use crate::{exec::ProcManager, worktree::RemoteWorktree};

type Server = ManagedExecServer<LocalManagedExecutor, ApprovalGate, DispatchLog>;
pub(crate) const MAX_SCOPES: usize = 32;
pub(crate) const MAX_RECORDS: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const OUTPUT_BYTES: NonZeroUsize = NonZeroUsize::new(64 * 1024).unwrap();

type Scope = Arc<tokio::sync::Mutex<Option<ScopeServer>>>;

#[derive(Clone, Default)]
pub(crate) struct ExecReceivers(Arc<SyncMutex<BTreeMap<[u8; 16], Scope>>>);

#[derive(Clone, Default)]
pub(crate) struct ReceiverWorkspaces(Arc<SyncMutex<BTreeMap<WorkspaceId, usize>>>);

impl ReceiverWorkspaces {
    pub(in crate::exec) fn is_active(&self, workspace: WorkspaceId) -> bool {
        self.0
            .lock()
            .expect("receiver Workspace lock")
            .contains_key(&workspace)
    }

    pub(crate) fn begin(&self, workspace: WorkspaceId) -> ReceiverOperation {
        *self
            .0
            .lock()
            .expect("receiver Workspace lock")
            .entry(workspace)
            .or_default() += 1;
        ReceiverOperation {
            workspaces: self.clone(),
            workspace,
        }
    }
}

pub(crate) struct ReceiverOperation {
    workspaces: ReceiverWorkspaces,
    workspace: WorkspaceId,
}

impl Drop for ReceiverOperation {
    fn drop(&mut self) {
        let mut workspaces = self.workspaces.0.lock().expect("receiver Workspace lock");
        if let std::collections::btree_map::Entry::Occupied(mut entry) =
            workspaces.entry(self.workspace)
        {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

pub(in crate::exec) struct ScopeServer {
    workspace: WorkspaceRegistration,
    writer: HostId,
    writer_generation: u64,
    epoch: u64,
    server: Server,
}

impl ProcManager {
    pub(crate) async fn serve_exec_frames(
        &self,
        mut connection: ExecConnection,
        first: bytes::Bytes,
    ) -> io::Result<()> {
        let peer = connection.peer();
        let challenge = connection.challenge();
        let mut first = Some(first);
        let mut last_request = 0;
        let mut managed = None;
        let mut terminal: Option<OriginFence> = None;
        loop {
            let wire = if let Some(first) = first.take() {
                Ok(Some(first))
            } else if let Some(fence) = terminal {
                let ttl = Duration::from_millis(fence.expires_ms.saturating_sub(self.now()));
                match tokio::time::timeout(ttl, connection.recv()).await {
                    Ok(result) => result,
                    Err(_) => return Ok(()),
                }
            } else {
                connection.recv().await
            };
            let Some(wire) = wire.map_err(io::Error::other)? else {
                return Ok(());
            };
            let (fence, frame) = ExecRequest::decode(&wire)
                .and_then(|request| request.verify(peer, &challenge, self.now()))
                .map_err(|error| match error {
                    ExecProtocolError::Expired | ExecProtocolError::InvalidSignature => {
                        io::Error::new(io::ErrorKind::PermissionDenied, error)
                    }
                    _ => io::Error::new(io::ErrorKind::InvalidData, error),
                })?;
            let RemoteFrame::Request { id, request } = frame else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected exec request",
                ));
            };
            if id <= last_request
                || terminal.is_some_and(|current| {
                    current.authority != fence.authority || current.target != fence.target
                })
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "repeated request or terminal fence changed",
                ));
            }
            last_request = id;
            let attaching = matches!(request, RemoteRequest::AttachTerminal { .. });
            let releasing = matches!(request, RemoteRequest::ReleaseTerminal { .. });
            let result = self
                .authorized_exec(&connection, &mut managed, fence, id, request)
                .await;
            let reply = result.unwrap_or_else(|error| RemoteFrame::Response {
                id,
                response: RemoteResponse::Error(error),
            });
            let revoked = matches!(
                &reply,
                RemoteFrame::Response {
                    response: RemoteResponse::Error(
                        RemoteError::Unauthorized | RemoteError::Fenced { .. }
                    ),
                    ..
                }
            );
            if revoked {
                drop(managed.take());
            } else if releasing {
                terminal = None;
            } else if terminal.is_some()
                || attaching
                    && matches!(
                        &reply,
                        RemoteFrame::Response {
                            response: RemoteResponse::TerminalAttached(_),
                            ..
                        }
                    )
            {
                terminal = Some(fence);
            }
            connection
                .send(reply.encode().map_err(io::Error::other)?)
                .await
                .map_err(io::Error::other)?;
            if revoked {
                return Ok(());
            }
        }
    }

    async fn authorized_exec(
        &self,
        connection: &ExecConnection,
        managed: &mut Option<RemoteExecConnection>,
        fence: OriginFence,
        id: u64,
        request: RemoteRequest,
    ) -> Result<RemoteFrame, RemoteError> {
        let target = fence.target;
        let (workspace, replicas, profile, worktrees, exec_exits, operation) = {
            let state = self.state.clone();
            if target.executor != state.kernel.host() {
                return Err(RemoteError::Unauthorized);
            }
            let workspace = state
                .kernel
                .workspace(target.workspace)
                .filter(|workspace| workspace.generation == target.checkout_generation)
                .ok_or(RemoteError::Unauthorized)?;
            state
                .ensure_workspace_writer(workspace.id)
                .map_err(|_| RemoteError::Unauthorized)?;
            let replicas = state.store.exec_replicas();
            let operation = state.receiver_workspaces.begin(workspace.id);
            (
                workspace,
                replicas,
                state.profile_root.clone(),
                state.worktrees.clone(),
                state.exec_exits.clone(),
                operation,
            )
        };
        connection
            .authorize(workspace.id, workspace.generation, AccessMode::Full)
            .map_err(|_| RemoteError::Unauthorized)?;
        let origin = observe_origin(&replicas, fence).await?;
        verify_effect(&fence, &workspace, &origin, &request, self.now())?;
        let policy_state = self.state.clone();
        policy_state
            .ensure_policy_workspace(&workspace)
            .await
            .map_err(remote_policy_error)?;
        check_remote_policy(&policy_state, &workspace, &request)?;
        let journal_root = profile.join("exec-dispatches");
        if !allows_exec_workspace(&workspace.root, &profile) {
            return Err(RemoteError::Unauthorized);
        }
        let scope = {
            let state = self.state.clone();
            state.exec_receivers.scope(target.volume)?
        };
        let mut scope = match scope.clone().try_lock_owned() {
            Ok(scope) => scope,
            Err(_) => {
                let scope = scope.lock_owned().await;
                // A preceding request may have held this scope across process I/O.
                self.verify_effect_current(connection, &replicas, fence, &workspace, &request)
                    .await?;
                scope
            }
        };
        if let RemoteRequest::ReadWorktreeDiff { key, action_digest } = &request {
            let receipt = DispatchLog::read_receipt(
                &journal_root,
                target.volume,
                target.workspace.0,
                target.checkout_generation,
                key.effect_id,
            )
            .map_err(|error| RemoteError::from(&error))?
            .ok_or(RemoteError::UnknownEffect)?;
            if receipt.key != *key
                || receipt.action_digest != *action_digest
                || !matches!(receipt.status.state, ManagedState::Exited { .. })
            {
                return Err(RemoteError::Unauthorized);
            }
            let diff = worktrees
                .remote_diff(target.instance, key.effect_id, *action_digest)
                .await
                .map_err(|error| RemoteError::from(&error.into()))?;
            self.verify_effect_current(connection, &replicas, fence, &workspace, &request)
                .await?;
            let bytes = postcard::to_stdvec(&diff)
                .map_err(|_| RemoteError::Invalid("invalid Worktree diff".into()))?;
            return Ok(RemoteFrame::Response {
                id,
                response: RemoteResponse::WorktreeDiff(bytes.into()),
            });
        }
        check_remote_policy(&policy_state, &workspace, &request)?;
        let epoch = fence.authority.lease_epoch;
        let mut managed_directory = None;
        if let RemoteRequest::StartManaged {
            key,
            launch,
            approval,
        } = &request
        {
            let digest =
                managed_action_digest(key, launch).map_err(|error| RemoteError::from(&error))?;
            if digest != origin.action_digest {
                return Err(RemoteError::Unauthorized);
            }
            ApprovalGate::new(
                ScopeId(target.volume),
                DeviceId::from_ed25519_bytes(fence.authority.writer.0),
            )
            .authorize(key, digest, approval, self.now())?;
            if !launch.context.is_empty() {
                let snapshot = RemoteWorktree::decode(&launch.context)
                    .map_err(|error| RemoteError::from(&error.into()))?;
                let (new_checkout, root, directory) = worktrees
                    .prepare_remote(
                        target.instance,
                        workspace.clone(),
                        snapshot,
                        key.effect_id,
                        digest,
                    )
                    .await
                    .map_err(|error| RemoteError::from(&error.into()))?;
                if let Err(error) = self
                    .verify_effect_current(connection, &replicas, fence, &workspace, &request)
                    .await
                {
                    drop(directory);
                    if new_checkout && let Err(error) = worktrees.reap(target.instance).await {
                        tracing::debug!(%error, "receiver Worktree cleanup deferred");
                    }
                    return Err(error);
                }
                managed_directory =
                    Some((*blake3::hash(&launch.context).as_bytes(), root, directory));
            }
            exec_exits
                .lock()
                .await
                .register(fence)
                .map_err(|error| RemoteError::from(&error.into()))?;
        }
        let session = AuthenticatedExecSession {
            scope_id: target.volume,
            fencing_epoch: epoch,
        };
        let mut connection_state = managed
            .take()
            .unwrap_or_else(|| RemoteExecConnection::new(session));
        if connection_state.session() != session {
            return Err(RemoteError::Unauthorized);
        }
        let authorize = connection
            .workspace_authorizer(workspace.id, workspace.generation, AccessMode::Full)
            .map_err(|_| RemoteError::Unauthorized)?;
        check_remote_policy(&policy_state, &workspace, &request)?;
        let clock = self.clock.clone();
        let (connection_state, reply) = tokio::task::spawn_blocking(move || {
            // Keep relocation fenced even when the submitting connection closes.
            let _operation = operation;
            let reply = tokio::runtime::Handle::current().block_on(async {
                if crate::platform::workspace::workspace_identity(&workspace.root).ok()
                    != Some(workspace.identity)
                {
                    return Err(RemoteError::Unauthorized);
                }
                let server = ScopeServer::server(
                    &mut scope,
                    &journal_root,
                    workspace,
                    fence,
                    matches!(request, RemoteRequest::Stop { .. }),
                )?;
                authorize().map_err(|_| RemoteError::Unauthorized)?;
                let now = clock.now_ms();
                if now >= fence.expires_ms {
                    return Err(RemoteError::Unauthorized);
                }
                // The sandbox reserves the digest and signed approval before
                // spawning, and owns the child independently of its connection.
                server
                    .executor_mut()
                    .set_managed_directory(managed_directory);
                let response = server
                    .handle(
                        &mut connection_state,
                        RemoteFrame::Request { id, request },
                        now,
                    )
                    .await
                    .map_err(|error| RemoteError::from(&error));
                server.executor_mut().set_managed_directory(None);
                response
            });
            (connection_state, reply)
        })
        .await
        .map_err(|error| {
            tracing::warn!(%error, "receiver execution worker stopped");
            RemoteError::Invalid("receiver execution worker stopped".into())
        })?;
        *managed = Some(connection_state);
        reply
    }

    async fn verify_effect_current(
        &self,
        connection: &ExecConnection,
        replicas: &ExecReplicasHandle,
        fence: OriginFence,
        workspace: &WorkspaceRegistration,
        request: &RemoteRequest,
    ) -> Result<(), RemoteError> {
        let origin = observe_origin(replicas, fence).await?;
        {
            let state = self.state.clone();
            if state.kernel.workspace(workspace.id) != Some(workspace.clone()) {
                return Err(RemoteError::Unauthorized);
            }
        }
        if crate::platform::workspace::workspace_identity(&workspace.root).ok()
            != Some(workspace.identity)
        {
            return Err(RemoteError::Unauthorized);
        }
        connection
            .authorize(workspace.id, workspace.generation, AccessMode::Full)
            .map_err(|_| RemoteError::Unauthorized)?;
        verify_effect(&fence, workspace, &origin, request, self.now())
    }
}

async fn observe_origin(
    replicas: &ExecReplicasHandle,
    fence: OriginFence,
) -> Result<ExecOrigin, RemoteError> {
    replicas
        .observe_exec_origin(fence.target, fence.authority)
        .await
        .map_err(|error| {
            tracing::debug!(%error, "canonical Session does not authorize remote execution");
            RemoteError::Unauthorized
        })
}

fn allows_exec_workspace(root: &Path, profile: &Path) -> bool {
    let uid = nix::unistd::geteuid();
    if uid.is_root() || root.starts_with(profile) || profile.starts_with(root) {
        return false;
    }
    let Ok(Some(user)) = nix::unistd::User::from_uid(uid) else {
        return false;
    };
    let Ok(home) = user.dir.canonicalize() else {
        return false;
    };
    if home.starts_with(root) {
        return false;
    }
    !root.components().any(|component| {
        let part = component.as_os_str().to_string_lossy().to_ascii_lowercase();
        matches!(
            part.as_str(),
            ".ssh"
                | ".gnupg"
                | ".aws"
                | ".kube"
                | ".config"
                | ".secrets"
                | ".octoii"
                | "keychains"
                | "credentials"
        )
    })
}

fn remote_policy_error(error: crate::error::DaemonError) -> RemoteError {
    match error {
        crate::error::DaemonError::Gate(octoii_core::GateError::PolicyApprovalRequired {
            ..
        }) => RemoteError::Unsupported("declarative policy requires human approval".into()),
        _ => RemoteError::Unauthorized,
    }
}

fn check_remote_policy(
    state: &crate::exec::ExecContext,
    workspace: &octoii_core::WorkspaceRegistration,
    request: &RemoteRequest,
) -> Result<(), RemoteError> {
    let policy = state
        .workspace_policy(workspace)
        .map_err(remote_policy_error)?;
    match request {
        RemoteRequest::StartManaged { launch, .. } => {
            policy
                .check_access(AccessMode::Full)
                .map_err(remote_policy_error)?;
            crate::exec::policy::check_spawn_tool(
                &policy,
                workspace,
                &launch.command.program.to_string_lossy(),
                &launch.command.args,
            )
            .map_err(remote_policy_error)
        }
        RemoteRequest::ReadOutput { .. } | RemoteRequest::ReadWorktreeDiff { .. } => policy
            .check_tool("proc.read", &[])
            .map_err(remote_policy_error),
        RemoteRequest::WriteStdin { .. } | RemoteRequest::InjectTerminalLine { .. } => policy
            .check_tool("proc.send", &[])
            .map_err(remote_policy_error),
        RemoteRequest::Stop { .. } => policy
            .check_tool("proc.stop", &[])
            .map_err(remote_policy_error),
        _ => Ok(()),
    }
}

fn verify_effect(
    fence: &OriginFence,
    workspace: &WorkspaceRegistration,
    origin: &ExecOrigin,
    request: &RemoteRequest,
    now: u64,
) -> Result<(), RemoteError> {
    let ExecTarget {
        executor,
        session,
        workspace: workspace_id,
        checkout_generation,
        instance,
        ..
    } = fence.target;
    let stopping = matches!(request, RemoteRequest::Stop { .. });
    let worktree_diff = matches!(request, RemoteRequest::ReadWorktreeDiff { .. });
    let worktree = matches!(origin.proc.isolation, ProcIsolation::Worktree { .. });
    if origin.authority != fence.authority
        || fence.authority.writer_generation == 0
        || fence.authority.lease_epoch == 0
        || now >= fence.expires_ms
        || fence.expires_ms > origin.expires_ms
        || workspace.id != workspace_id
        || workspace.generation != checkout_generation
        || origin.session.id != session
        || origin.session.workspace != workspace_id
        || origin.proc.session_id != session
        || origin.proc.host != executor
        || origin.proc.instance() != instance
        || origin.policy.instance != instance
        || origin.policy.checkout_generation != checkout_generation
        || origin.stopping != stopping
        || (!stopping && !worktree_diff && origin.launch_epoch != fence.authority.lease_epoch)
    {
        return Err(RemoteError::Unauthorized);
    }
    let terminal = origin.proc.driver == DriverKind::RemoteTerminal;
    let key = match request {
        RemoteRequest::StartManaged { key, launch, .. }
            if matches!(launch.mode, LaunchMode::Pty(_)) == terminal
                && match launch.mode {
                    LaunchMode::Pty(size) => bounded_terminal_size(size),
                    LaunchMode::Pipes => true,
                }
                && launch.command.program.is_absolute()
                && launch.command.env.is_empty()
                && worktree != launch.context.is_empty()
                && launch.command.cwd.as_ref() == Some(&workspace.root) =>
        {
            key
        }
        RemoteRequest::Attach { key } | RemoteRequest::Poll { key } => key,
        RemoteRequest::Stop { key, action_digest } if *action_digest == origin.action_digest => key,
        RemoteRequest::ReadWorktreeDiff { key, action_digest }
            if worktree
                && matches!(origin.proc.state, ProcState::Exited { .. })
                && *action_digest == origin.action_digest =>
        {
            key
        }
        RemoteRequest::ReadOutput { key, stream, .. }
            if (*stream == OutputStream::Terminal) == terminal =>
        {
            key
        }
        RemoteRequest::AttachTerminal {
            key,
            control: false,
        } if terminal => key,
        RemoteRequest::AttachTerminal { key, control: true }
        | RemoteRequest::WriteStdin { key, .. }
        | RemoteRequest::InjectTerminalLine { key, .. }
            if terminal && origin.proc.state.accepts_input() =>
        {
            key
        }
        RemoteRequest::Resize { key, size }
            if terminal && origin.proc.state.accepts_input() && bounded_terminal_size(*size) =>
        {
            key
        }
        RemoteRequest::ReleaseTerminal { key } if terminal => key,
        _ => return Err(RemoteError::Unauthorized),
    };
    if *key != fence.target.effect_key(origin.launch_epoch) {
        return Err(RemoteError::Unauthorized);
    }
    Gate::authorize_remote_command(
        &origin.proc,
        fence.caller_ceiling,
        matches!(request, RemoteRequest::StartManaged { .. }),
    )
    .map_err(|_| RemoteError::Unauthorized)
}

fn bounded_terminal_size(size: octoii_sandbox::PtySize) -> bool {
    octoii_core::PtySize {
        cols: size.cols,
        rows: size.rows,
    }
    .is_valid()
}

impl ExecReceivers {
    pub(in crate::exec) fn scopes(&self) -> Vec<Scope> {
        self.0
            .lock()
            .expect("Exec receiver registry lock")
            .values()
            .cloned()
            .collect()
    }

    pub(in crate::exec) fn refresh(scopes: Vec<Scope>) {
        for scope in scopes {
            if let Ok(mut scope) = scope.try_lock()
                && let Some(server) = scope.as_mut()
                && let Err(error) = server.server.refresh_owned()
            {
                tracing::warn!(?error, "could not journal remote Proc completion");
            }
        }
    }

    fn scope(&self, id: [u8; 16]) -> Result<Scope, RemoteError> {
        let mut scopes = self.0.lock().expect("Exec receiver registry lock");
        if let Some(scope) = scopes.get(&id) {
            return Ok(scope.clone());
        }
        if scopes.len() >= MAX_SCOPES {
            return Err(RemoteError::Capacity);
        }
        let scope = Scope::default();
        scopes.insert(id, scope.clone());
        Ok(scope)
    }
}

impl ScopeServer {
    fn server<'a>(
        slot: &'a mut Option<Self>,
        root: &Path,
        workspace: WorkspaceRegistration,
        fence: OriginFence,
        exact_stop: bool,
    ) -> Result<&'a mut Server, RemoteError> {
        let scope = fence.target.volume;
        let epoch = fence.authority.lease_epoch;
        let writer = fence.authority.writer;
        let writer_generation = fence.authority.writer_generation;
        if let Some(current) = slot.as_mut() {
            let fenced = RemoteError::Fenced {
                current_epoch: current.epoch,
            };
            if current.writer != writer
                || current.writer_generation != writer_generation
                || epoch < current.epoch
            {
                return Err(fenced);
            }
            if current.workspace != workspace {
                if current.workspace.id != workspace.id
                    || workspace.generation <= current.workspace.generation
                {
                    return Err(fenced);
                }
                current.server.refresh_owned()?;
                if current.server.has_unresolved() {
                    return Err(fenced);
                }
                *slot = None;
            }
        }
        if slot.is_none() {
            let opened = || -> octoii_sandbox::Result<_> {
                files::private_directory(root)?;
                let paths = PathPolicy::new([workspace.root.clone()])?;
                let opened = paths.directory_metadata(&workspace.root)?;
                if opened.dev() != workspace.identity.device
                    || opened.ino() != workspace.identity.inode
                {
                    return Err(octoii_sandbox::SandboxError::ProcessChanged);
                }
                let log = DispatchLog::open(
                    root,
                    scope,
                    workspace.id.0,
                    workspace.generation,
                    MAX_RECORDS,
                )?;
                let records: Vec<_> = log.records().collect();
                let executor = LocalManagedExecutor::new(
                    paths,
                    PlatformSandbox::Workspace {
                        root: workspace.root.clone(),
                    },
                );
                Ok((executor, log, records))
            };
            let (executor, log, records) = opened().map_err(|error| RemoteError::from(&error))?;
            let config = ManagedExecConfig {
                scope_id: scope,
                fencing_epoch: epoch,
                max_records: MAX_RECORDS,
                output_capacity: OUTPUT_BYTES,
            };
            let authorization =
                ApprovalGate::new(ScopeId(scope), DeviceId::from_ed25519_bytes(writer.0));
            let server = ManagedExecServer::restore(config, executor, authorization, log, records)?;
            *slot = Some(Self {
                workspace,
                writer,
                writer_generation,
                epoch,
                server,
            });
        }
        let session = slot.as_mut().expect("scope was opened");
        if epoch != session.epoch {
            if exact_stop {
                session.server.fence_epoch(epoch)?;
            } else {
                session.server.refresh_owned()?;
                session.server.advance_epoch(epoch)?;
            }
            session.epoch = epoch;
        }
        Ok(&mut session.server)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use octoii_core::{
        AccountSource, DriverKind, HostId, ProcId, ProcInstance, ProcKind, ProcPolicy, ProcRecord,
        ProcState, SessionId, SessionRecord, WorkMode, WorkspaceId, WorkspaceIdentity,
    };

    use crate::peer_mesh::protocol::ExecAuthority;

    use super::*;

    #[test]
    fn receiver_registry_shares_bounded_scopes_across_clones() {
        let registry = ExecReceivers::default();
        let first = registry.scope([0; 16]).unwrap();
        let active_scope = first.try_lock().unwrap();
        let maintenance = registry.clone();

        for index in 1..MAX_SCOPES {
            let id = [u8::try_from(index).unwrap(); 16];
            maintenance.scope(id).unwrap();
        }

        assert_eq!(registry.scopes().len(), MAX_SCOPES);
        assert!(matches!(
            registry.scope([u8::MAX; 16]),
            Err(RemoteError::Capacity)
        ));
        let existing = maintenance.scope([0; 16]).unwrap();
        assert!(Arc::ptr_eq(&first, &existing));
        drop(active_scope);
    }

    #[test]
    fn rejects_stale_authority_checkout_proc_and_effect_coordinates() {
        let workspace = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            root: PathBuf::from("/workspace"),
            generation: 2,
            identity: WorkspaceIdentity {
                device: 3,
                inode: 4,
            },
        };
        let target = ExecTarget {
            executor: HostId([5; 32]),
            session: SessionId([6; 16]),
            volume: [7; 16],
            workspace: workspace.id,
            checkout_generation: workspace.generation,
            instance: ProcInstance {
                proc_id: ProcId([8; 16]),
                instance_gen: 9,
            },
        };
        let authority = ExecAuthority {
            writer: HostId([10; 32]),
            writer_generation: 11,
            lease_epoch: 12,
        };
        let mut origin = ExecOrigin {
            authority,
            expires_ms: 200,
            session: SessionRecord {
                id: target.session,
                workspace: workspace.id,
                title: "remote test".into(),
                created_ms: 1,
            },
            proc: ProcRecord {
                id: target.instance.proc_id,
                instance_gen: target.instance.instance_gen,
                display_ref: "p3".into(),
                name: None,
                depth: 0,
                budget: Default::default(),
                isolation: Default::default(),
                session_id: target.session,
                kind: ProcKind::Command,
                spawned_by: None,
                host: target.executor,
                driver: DriverKind::RemoteCommand,
                provider_binding: None,
                account_source: AccountSource::Default,
                access_mode: AccessMode::Full,
                work_mode: WorkMode::Execute,
                state: ProcState::Running,
                cwd_hint: String::new(),
                created_ms: 2,
                exited_ms: None,
            },
            policy: ProcPolicy {
                instance: target.instance,
                checkout_generation: workspace.generation,
                requirements: Default::default(),
                granted_caps: Default::default(),
                verified_caps: None,
                usage: Default::default(),
                spawn_turn: None,
                settled_turn: None,
                operator_configured: false,
            },
            stopping: false,
            launch_epoch: authority.lease_epoch,
            action_digest: [15; 32],
        };
        let fence = OriginFence {
            authority,
            target,
            caller_ceiling: AccessMode::Full,
            expires_ms: 150,
        };
        let request = RemoteRequest::Poll {
            key: target.effect_key(authority.lease_epoch),
        };
        let invalid_fences = [
            OriginFence {
                authority: ExecAuthority {
                    writer_generation: 10,
                    ..authority
                },
                ..fence
            },
            OriginFence {
                authority: ExecAuthority {
                    lease_epoch: 11,
                    ..authority
                },
                ..fence
            },
            OriginFence {
                target: ExecTarget {
                    checkout_generation: 1,
                    ..target
                },
                ..fence
            },
            OriginFence {
                target: ExecTarget {
                    instance: ProcInstance {
                        instance_gen: 8,
                        ..target.instance
                    },
                    ..target
                },
                ..fence
            },
            OriginFence {
                target: ExecTarget {
                    executor: HostId([13; 32]),
                    ..target
                },
                ..fence
            },
            OriginFence {
                caller_ceiling: AccessMode::Auto,
                ..fence
            },
            OriginFence {
                expires_ms: 201,
                ..fence
            },
        ];
        for rejected in invalid_fences {
            assert_eq!(
                verify_effect(&rejected, &workspace, &origin, &request, 100),
                Err(RemoteError::Unauthorized)
            );
        }
        assert_eq!(
            verify_effect(&fence, &workspace, &origin, &request, 150),
            Err(RemoteError::Unauthorized)
        );
        let foreign_effect = RemoteRequest::Poll {
            key: ExecTarget {
                instance: ProcInstance {
                    proc_id: ProcId([14; 16]),
                    ..target.instance
                },
                ..target
            }
            .effect_key(authority.lease_epoch),
        };
        assert_eq!(
            verify_effect(&fence, &workspace, &origin, &foreign_effect, 100),
            Err(RemoteError::Unauthorized)
        );
        assert_eq!(
            verify_effect(
                &fence,
                &workspace,
                &origin,
                &RemoteRequest::UnsubscribeOutput { subscription: 1 },
                100
            ),
            Err(RemoteError::Unauthorized)
        );
        let stop = |epoch, action_digest| RemoteRequest::Stop {
            key: target.effect_key(epoch),
            action_digest,
        };
        assert_eq!(
            verify_effect(
                &fence,
                &workspace,
                &origin,
                &stop(origin.launch_epoch, origin.action_digest),
                100
            ),
            Err(RemoteError::Unauthorized)
        );
        origin.stopping = true;
        origin.launch_epoch -= 1;
        assert_eq!(
            verify_effect(
                &fence,
                &workspace,
                &origin,
                &stop(origin.launch_epoch, origin.action_digest),
                100
            ),
            Ok(())
        );
        for rejected in [
            request,
            stop(authority.lease_epoch, origin.action_digest),
            stop(origin.launch_epoch, [0; 32]),
        ] {
            assert_eq!(
                verify_effect(&fence, &workspace, &origin, &rejected, 100),
                Err(RemoteError::Unauthorized)
            );
        }
    }
}
