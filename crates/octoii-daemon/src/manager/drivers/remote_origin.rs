use std::{path::PathBuf, time::Duration};

use bytes::Bytes;
use octoii_core::{
    AccessMode, CallerPrincipal, DriverAdmission, DriverKind, GateError, Operation, ProcDriver,
    ProcHost, ProcId, ProcRef, ProcState, SessionId, SpawnRequest, SyscallReply,
};
use octoii_e2ee::{DeviceId, ScopeId, SignedApproval};
use octoii_sandbox::{
    CommandSpec,
    remote::{
        ManagedLaunch, ManagedState, RemoteFrame, RemoteRequest, RemoteResponse,
        managed_action_digest,
    },
};

use crate::{
    exec_peer::{ExecConnection, ExecEndpoint},
    exec_protocol::{ExecRequest, ExecTarget, OriginFence},
};

use crate::manager::{ProcManager, Result, State, host_error};

const REQUEST_LIMIT: Duration = Duration::from_secs(8);
const FENCE_AGE_MS: u64 = 15_000;

impl ProcManager {
    pub(crate) async fn spawn_remote_command(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        executor: ProcHost,
        checkout: PathBuf,
        command: Vec<String>,
    ) -> Result<SyscallReply> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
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
        let launch = ManagedLaunch::pipes(CommandSpec {
            program: program.clone(),
            args: args.clone(),
            env: Default::default(),
            cwd: Some(checkout),
        });
        let mut connection = endpoint.dial(executor).await.map_err(host_error)?;
        let fence = {
            let mut state = self.state.lock().await;
            state.ensure_writer()?;
            let now = self.now();
            let old = state.kernel.snapshot();
            let mut next = state.kernel.clone();
            let spec = next.begin_remote_command(
                principal,
                session,
                executor,
                SpawnRequest {
                    program: program.into_os_string().into_string().map_err(|_| {
                        GateError::InvalidRequest("invalid remote program path".into())
                    })?,
                    args,
                    access_mode: AccessMode::Full,
                    driver: DriverKind::RemoteCommand,
                    ..Default::default()
                },
                ProcId(rand::random()),
                now,
            )?;
            state.publish(&old, next).await?;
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
        let mut state = self.state.lock().await;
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

    pub(crate) async fn refresh_remote_command(
        &self,
        principal: &CallerPrincipal,
        target: ProcRef,
    ) -> Result<SyscallReply> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let endpoint = self.exec_endpoint().ok_or_else(exec_unavailable)?;
        let fence = {
            let state = self.state.lock().await;
            state.ensure_writer()?;
            let now = self.now();
            let instance = state.resolve(principal, &target, Operation::ReadProc, now)?;
            let record = state.kernel.proc(instance)?;
            if record.driver != DriverKind::RemoteCommand || record.host == state.kernel.host() {
                return Err(GateError::Unsupported("expected a remote command".into()).into());
            }
            if record.state.is_terminal() {
                return Ok(SyscallReply::Process(record.clone()));
            }
            let workspace = state
                .kernel
                .session(record.session_id)
                .ok_or(GateError::UnknownSession)?
                .workspace;
            let policy = state.kernel.policy(instance)?;
            let (authority, lease) = state
                .store
                .publish_exec_authority(record.session_id)
                .await?;
            let target = ExecTarget {
                executor: record.host,
                session: record.session_id,
                volume: lease.volume.0,
                workspace,
                checkout_generation: policy.checkout_generation,
                instance,
            };
            let expires_ms = lease
                .expires_hlc
                .physical_ms
                .min(now.saturating_add(FENCE_AGE_MS));
            OriginFence {
                authority,
                target,
                caller_ceiling: AccessMode::Full,
                expires_ms,
            }
        };
        let mut connection = endpoint
            .dial(fence.target.executor)
            .await
            .map_err(host_error)?;
        let key = fence.target.effect_key(fence.authority.lease_epoch);
        let observed = exchange(
            endpoint,
            &mut connection,
            fence,
            RemoteRequest::Poll { key },
        )
        .await?;
        let mut state = self.state.lock().await;
        state
            .publish_remote_state(fence.target, proc_state(observed), self.now())
            .await?;
        Ok(SyscallReply::Process(
            state.kernel.proc(fence.target.instance)?.clone(),
        ))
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
    type Error = octoii_client::rpc::RpcError;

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
    let signed = ExecRequest::sign(
        fence,
        &connection.challenge(),
        endpoint.signer(),
        &RemoteFrame::Request { id: 1, request },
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
            id: 1,
            response: RemoteResponse::Managed(status),
        } => Ok(status.state),
        RemoteFrame::Response {
            id: 1,
            response: RemoteResponse::Error(error),
        } => Err(host_error(format_args!(
            "remote exec rejected request: {error:?}"
        ))),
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

impl State {
    async fn publish_remote_state(
        &mut self,
        target: ExecTarget,
        observed: ProcState,
        now: u64,
    ) -> Result<()> {
        self.ensure_writer()?;
        let instance = target.instance;
        let record = self.kernel.proc(instance)?;
        let generation = self.kernel.policy(instance)?.checkout_generation;
        if record.host != target.executor
            || record.driver != DriverKind::RemoteCommand
            || record.session_id != target.session
            || generation != target.checkout_generation
        {
            return Err(GateError::StaleInstance.into());
        }
        if record.state.is_terminal() || record.state == observed {
            return Ok(());
        }
        let old = self.kernel.snapshot();
        let mut next = self.kernel.clone();
        if observed == ProcState::Running {
            next.complete_start(instance, DriverAdmission::remote_command(), now)?;
        } else {
            next.transition(instance, observed, now)?;
        }
        self.publish(&old, next).await
    }
}
