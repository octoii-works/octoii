use std::{path::PathBuf, time::Duration};

use bytes::Bytes;
use octoii_e2ee::{DeviceId, ScopeId, SignedApproval};
use octoii_exec_proto::frame::{
    ManagedLaunch, ManagedState, OutputStream, RemoteFrame, RemoteRequest, RemoteResponse,
    managed_action_digest,
};
use octoii_sandbox::CommandSpec;
use {
    octoii_core::{
        AccessMode, CallerPrincipal, DriverAdmission, DriverKind, ExecutorEntrance, GateError,
        Operation, PipeChunk, PipeRead, ProcDriver, ProcHost, ProcId, ProcInstance, ProcIsolation,
        ProcRef, ProcState, SpawnRequest,
    },
    octoii_protocol::syscall::{SyscallReply, WorktreeDiff},
};

use crate::{
    peer_mesh::protocol::{ExecRequest, ExecTarget, OriginFence},
    peer_mesh::transport::{ExecConnection, ExecEndpoint},
};

use crate::{
    exec::{ExecContext, ProcManager, Result, host_error, policy::check_spawn_tool},
    worktree::RemoteWorktree,
};

const REQUEST_LIMIT: Duration = Duration::from_secs(8);
const FENCE_AGE_MS: u64 = 15_000;

fn check_remote_launch_policy(
    state: &ExecContext,
    workspace: &octoii_core::WorkspaceRegistration,
    launch: &ManagedLaunch,
) -> Result<()> {
    let policy = state.workspace_policy(workspace)?;
    policy.check_access(AccessMode::Full)?;
    check_spawn_tool(
        &policy,
        workspace,
        &launch.command.program.to_string_lossy(),
        &launch.command.args,
    )
}

impl ProcManager {
    pub(crate) async fn spawn_remote_command(
        &self,
        principal: &CallerPrincipal,
        spec: octoii_protocol::syscall::RemoteSpawnRequest,
    ) -> Result<SyscallReply> {
        let octoii_protocol::syscall::RemoteSpawnRequest {
            session,
            executor,
            checkout,
            name,
            command,
            initial_pty_size,
            isolation,
            sync_dirty,
        } = spec;
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        if sync_dirty && !matches!(isolation, ProcIsolation::Worktree { .. }) {
            return Err(GateError::InvalidRequest(
                "dirty synchronization requires Worktree isolation".into(),
            )
            .into());
        }
        let endpoint = self.exec_endpoint().ok_or_else(exec_unavailable)?;
        let executor = match executor {
            ProcHost::Id(host) => host,
            ProcHost::Name(name) => endpoint
                .resolve(&name)
                .map_err(|_| GateError::UnknownHost)?,
        };
        let mut command = command.into_iter();
        let program = PathBuf::from(command.next().unwrap_or_default());
        if !program.is_absolute() || !checkout.is_absolute() {
            return Err(GateError::InvalidRequest(
                "remote program and checkout must be absolute".into(),
            )
            .into());
        }
        let args: Vec<_> = command.collect();
        let command = CommandSpec {
            program: program.clone(),
            args: args.clone(),
            env: Default::default(),
            cwd: Some(checkout),
        };
        let (mut launch, driver) = match initial_pty_size {
            Some(size) => (
                ManagedLaunch::pty(
                    command,
                    octoii_sandbox::PtySize {
                        cols: size.cols,
                        rows: size.rows,
                    },
                ),
                DriverKind::RemoteTerminal,
            ),
            None => (ManagedLaunch::pipes(command), DriverKind::RemoteCommand),
        };
        let state = self.state.clone();
        state.kernel.authorize(
            principal,
            Operation::CreateExecutor(ExecutorEntrance::Spawn(session)),
            self.now(),
        )?;
        let policy_workspace = state.policy_workspace(session)?;
        state.ensure_policy_workspace(&policy_workspace).await?;
        check_remote_launch_policy(&state, &policy_workspace, &launch)?;

        let mut connection = endpoint.dial(executor).await.map_err(host_error)?;
        let prepared_workspace = if let ProcIsolation::Worktree { base_ref } = &isolation {
            let source = {
                let state = self.state.clone();
                state.kernel.authorize(
                    principal,
                    Operation::CreateExecutor(ExecutorEntrance::Spawn(session)),
                    self.now(),
                )?;
                state.ensure_session_writer(session)?;
                let session = state
                    .kernel
                    .session(session)
                    .ok_or(GateError::UnknownSession)?;
                state
                    .kernel
                    .workspace(session.workspace)
                    .ok_or(GateError::UnknownWorkspace)?
                    .clone()
            };
            launch.context = RemoteWorktree::capture(&source, base_ref.as_deref(), sync_dirty)
                .await
                .map_err(host_error)?;
            Some(source)
        } else {
            None
        };
        let fence = {
            let mut state = ExecContext::clone(&self.state);
            state.ensure_session_writer(session)?;
            if let Some(source) = prepared_workspace
                && state.kernel.workspace(source.id) != Some(source)
            {
                return Err(GateError::StaleWorkspace.into());
            }
            let now = self.now();
            check_remote_launch_policy(&state, &policy_workspace, &launch)?;
            let mut request = SpawnRequest {
                program: program
                    .into_os_string()
                    .into_string()
                    .map_err(|_| GateError::InvalidRequest("invalid remote program path".into()))?,
                args,
                name,
                access_mode: AccessMode::Full,
                driver,
                isolation,
                initial_pty_size,
                ..Default::default()
            };
            state
                .workspace_policy(&policy_workspace)?
                .cap_budget(&mut request);
            let (spec, delta) = state.kernel.stage(|tx| {
                tx.begin_remote_command(
                    principal,
                    session,
                    executor,
                    request,
                    ProcId(rand::random()),
                    now,
                )
            })?;
            if spec.workspace_id != policy_workspace.id
                || spec.checkout_generation != policy_workspace.generation
            {
                return Err(GateError::StaleWorkspace.into());
            }
            state.publish(delta).await?;
            let (authority, lease) = state.store.publish_exec_authority(session).await?;
            let target = ExecTarget {
                executor,
                session,
                volume: lease.volume.0,
                workspace: spec.workspace_id,
                checkout_generation: spec.checkout_generation,
                instance: spec.instance,
            };
            let expires_ms = lease
                .expires_hlc
                .physical_ms
                .min(now.saturating_add(FENCE_AGE_MS));
            let fence = OriginFence {
                authority,
                target,
                caller_ceiling: AccessMode::Full,
                expires_ms,
            };
            let key = fence.target.effect_key(fence.authority.lease_epoch);
            let action_digest = managed_action_digest(&key, &launch).map_err(host_error)?;
            state
                .store
                .reserve_remote_launch(fence, action_digest, &lease)
                .await?;
            fence
        };
        let key = fence.target.effect_key(fence.authority.lease_epoch);
        let request = (|| {
            check_remote_launch_policy(&state, &policy_workspace, &launch)?;
            let signer = endpoint.signer();
            let mut approval = SignedApproval {
                version: SignedApproval::VERSION,
                scope_id: ScopeId(key.scope_id),
                epoch: key.fencing_epoch,
                effect_id: key.effect_id,
                action_digest: managed_action_digest(&key, &launch).map_err(host_error)?,
                expires_at: fence.expires_ms,
                writer: DeviceId::from_ed25519_key(&signer.verifying_key()),
                signature: [0; 64],
            };
            approval.sign(signer).map_err(host_error)?;
            Ok(RemoteRequest::StartManaged {
                key,
                launch,
                approval: Bytes::from(approval.encode().map_err(host_error)?),
            })
        })();
        let result = match request {
            Ok(request) => {
                RemoteDriver {
                    endpoint,
                    connection: &mut connection,
                    fence,
                }
                .spawn(request)
                .await
            }
            Err(error) => Err(error),
        };
        let mut state = ExecContext::clone(&self.state);
        let instance = fence.target.instance;
        let observed = match result {
            Ok(observed) => proc_state(observed),
            Err(error) => {
                tracing::warn!(proc = %instance.proc_id, %error, "remote launch outcome is unknown");
                ProcState::Unknown
            }
        };
        state
            .publish_remote_state(fence.target, observed, self.now())
            .await?;
        Ok(SyscallReply::Spawned(state.kernel.proc(instance)?.clone()))
    }

    pub(crate) async fn read_remote_worktree_diff(
        &self,
        principal: &CallerPrincipal,
        target: &ProcRef,
    ) -> Result<SyscallReply> {
        let endpoint = self.exec_endpoint().ok_or_else(exec_unavailable)?;
        let (fence, key, action_digest) = {
            let mut state = ExecContext::clone(&self.state);
            let now = self.now();
            let instance = state.resolve(principal, target, Operation::ReadProc, now)?;
            let record = state.kernel.proc(instance)?;
            if !record.driver.is_remote()
                || !matches!(record.isolation, ProcIsolation::Worktree { .. })
                || !matches!(record.state, ProcState::Exited { .. })
            {
                return Err(GateError::InvalidTransition.into());
            }
            let fence = state.remote_fence(instance, now).await?;
            let (epoch, action_digest) = state.store.reserved_remote_launch(fence).await?;
            (fence, fence.target.effect_key(epoch), action_digest)
        };
        let mut connection = endpoint
            .dial(fence.target.executor)
            .await
            .map_err(host_error)?;
        let RemoteResponse::WorktreeDiff(bytes) = exchange_reply(
            endpoint,
            &mut connection,
            fence,
            1,
            RemoteRequest::ReadWorktreeDiff { key, action_digest },
        )
        .await?
        else {
            return Err(host_error("invalid remote Worktree response"));
        };
        let (diff, trailing): (WorktreeDiff, _) =
            postcard::take_from_bytes(&bytes).map_err(host_error)?;
        if !trailing.is_empty() {
            return Err(host_error("remote Worktree response has trailing data"));
        }
        Ok(SyscallReply::WorktreeDiff(diff))
    }

    pub(crate) async fn read_remote_command(
        &self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        since: Option<u64>,
    ) -> Result<SyscallReply> {
        let endpoint = self.exec_endpoint().ok_or_else(exec_unavailable)?;
        let fence = {
            let mut state = ExecContext::clone(&self.state);
            state
                .kernel
                .authorize(principal, Operation::ReadProc(instance), self.now())?;
            state.remote_fence(instance, self.now()).await?
        };
        let mut connection = endpoint
            .dial(fence.target.executor)
            .await
            .map_err(host_error)?;
        let offset = since.unwrap_or(0);
        let mut read = async |id, stream| {
            let response = exchange_reply(
                endpoint,
                &mut connection,
                fence,
                id,
                RemoteRequest::ReadOutput {
                    key: fence.target.effect_key(fence.authority.lease_epoch),
                    stream,
                    offset,
                    max_bytes: 32 * 1024,
                },
            )
            .await?;
            match response {
                RemoteResponse::Output(chunk) if chunk.stream == stream => Ok(PipeChunk {
                    offset: chunk.offset,
                    next_offset: chunk.next_offset,
                    eof: chunk.eof,
                    gap: chunk.offset > offset,
                    bytes: chunk.data.to_vec(),
                }),
                _ => Err(host_error("invalid remote output reply")),
            }
        };
        let stdout = read(1, OutputStream::Stdout).await?;
        let stderr = read(2, OutputStream::Stderr).await?;
        let state = self.state.clone();
        state
            .kernel
            .authorize(principal, Operation::ReadProc(instance), self.now())?;
        Ok(SyscallReply::Pipe(PipeRead { stdout, stderr }))
    }
}

struct RemoteDriver<'a> {
    endpoint: &'a ExecEndpoint,
    connection: &'a mut ExecConnection,
    fence: OriginFence,
}

impl ProcDriver for RemoteDriver<'_> {
    type Launch = RemoteRequest;
    type Handle = ManagedState;
    type Error = crate::error::DaemonError;

    async fn spawn(self, request: RemoteRequest) -> Result<ManagedState> {
        exchange(self.endpoint, self.connection, self.fence, request).await
    }
}

fn exec_unavailable() -> GateError {
    GateError::Unsupported("remote exec endpoint is unavailable".into())
}

async fn exchange(
    endpoint: &ExecEndpoint,
    connection: &mut ExecConnection,
    fence: OriginFence,
    request: RemoteRequest,
) -> Result<ManagedState> {
    match exchange_reply(endpoint, connection, fence, 1, request).await? {
        RemoteResponse::Managed(status) => Ok(status.state),
        _ => Err(host_error("invalid remote exec response")),
    }
}

pub(super) async fn exchange_reply(
    endpoint: &ExecEndpoint,
    connection: &mut ExecConnection,
    fence: OriginFence,
    id: u64,
    request: RemoteRequest,
) -> Result<RemoteResponse> {
    let signed = ExecRequest::sign(
        fence,
        &connection.challenge(),
        endpoint.signer(),
        &RemoteFrame::Request { id, request },
    )
    .map_err(host_error)?
    .encode()
    .map_err(host_error)?;
    let wire = tokio::time::timeout(REQUEST_LIMIT, async {
        connection.send(signed).await?;
        connection.recv().await
    })
    .await
    .map_err(host_error)?
    .map_err(host_error)?
    .ok_or_else(|| host_error("remote exec connection closed"))?;
    match RemoteFrame::decode(wire).map_err(host_error)? {
        RemoteFrame::Response {
            id: received,
            response,
        } if received == id => match response {
            RemoteResponse::Error(error) => Err(host_error(format_args!(
                "remote exec rejected request: {error:?}"
            ))),
            response => Ok(response),
        },
        _ => Err(host_error("invalid remote exec response")),
    }
}

fn proc_state(state: ManagedState) -> ProcState {
    match state {
        ManagedState::Running(_) => ProcState::Running,
        ManagedState::Exited { exit, .. } => ProcState::Exited { code: exit.code },
        ManagedState::Reaped(_) => ProcState::Exited { code: None },
        ManagedState::Abandoned => ProcState::Lost,
        ManagedState::Interrupted | ManagedState::Orphaned(_) => ProcState::Unknown,
    }
}

impl ExecContext {
    pub(super) async fn remote_fence(
        &mut self,
        instance: ProcInstance,
        now: u64,
    ) -> Result<OriginFence> {
        let record = self.kernel.proc(instance)?;
        self.ensure_session_writer(record.session_id)?;
        if !record.driver.is_remote() || record.host == self.kernel.host() {
            return Err(GateError::Unsupported("expected a remote command".into()).into());
        }
        let workspace = self
            .kernel
            .session(record.session_id)
            .ok_or(GateError::UnknownSession)?
            .workspace;
        let policy = self.kernel.policy(instance)?;
        let store = self.store.clone();
        let (authority, lease) = store.publish_exec_authority(record.session_id).await?;
        if self.kernel.proc(instance)? != record || self.kernel.policy(instance)? != policy {
            return Err(GateError::StaleInstance.into());
        }
        self.ensure_session_writer(record.session_id)?;
        let target = ExecTarget {
            executor: record.host,
            session: record.session_id,
            volume: lease.volume.0,
            workspace,
            checkout_generation: policy.checkout_generation,
            instance,
        };
        Ok(OriginFence {
            authority,
            target,
            caller_ceiling: AccessMode::Full,
            expires_ms: lease
                .expires_hlc
                .physical_ms
                .min(now.saturating_add(FENCE_AGE_MS)),
        })
    }

    pub(super) async fn publish_remote_state(
        &mut self,
        target: ExecTarget,
        observed: ProcState,
        now: u64,
    ) -> Result<()> {
        self.ensure_session_writer(target.session)?;
        let instance = target.instance;
        let record = self.kernel.proc(instance)?;
        let generation = self.kernel.policy(instance)?.checkout_generation;
        if record.host != target.executor
            || !record.driver.is_remote()
            || record.session_id != target.session
            || generation != target.checkout_generation
        {
            return Err(GateError::StaleInstance.into());
        }
        if record.state.is_terminal() || record.state == observed {
            return Ok(());
        }
        let (_, delta) = self.kernel.stage(|tx| {
            if observed == ProcState::Running {
                tx.complete_start(instance, DriverAdmission::remote_command(), now)?;
            } else {
                tx.transition(instance, observed, now)?;
            }
            Ok(())
        })?;
        self.publish(delta).await
    }
}
