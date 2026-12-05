use std::{collections::BTreeMap, io, num::NonZeroUsize, os::unix::fs::MetadataExt, path::Path};

use octoii_core::{AccessMode, Gate, HostId, WorkspaceRegistration};
use octoii_e2ee::{DeviceId, ScopeId};
use octoii_sandbox::{
    LocalExecutor, PathPolicy, PlatformSandbox,
    approval::ApprovalGate,
    remote::{
        AuthenticatedExecSession, DispatchLog, LaunchMode, ManagedExecConfig, ManagedExecServer,
        RemoteError, RemoteFrame, RemoteRequest, RemoteResponse, StartAuthorization,
        managed_action_digest,
    },
};

use crate::{
    exec_peer::ExecConnection,
    exec_protocol::{ExecProtocolError, ExecRequest, ExecTarget, OriginFence},
    state::{ExecOrigin, files},
};

use crate::manager::ProcManager;

type Server = ManagedExecServer<LocalExecutor, ApprovalGate, DispatchLog>;
pub(crate) const MAX_SCOPES: usize = 32;
pub(crate) const MAX_RECORDS: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const OUTPUT_BYTES: NonZeroUsize = NonZeroUsize::new(64 * 1024).unwrap();

#[derive(Default)]
pub(crate) struct ExecReceivers(BTreeMap<[u8; 16], ScopeServer>);

struct ScopeServer {
    workspace: WorkspaceRegistration,
    writer: HostId,
    writer_generation: u64,
    epoch: u64,
    server: Server,
}

impl ProcManager {
    pub(crate) async fn receive_exec(&self, mut connection: ExecConnection) -> io::Result<()> {
        let peer = connection.peer();
        let challenge = connection.challenge();
        let mut last_request = 0;
        while let Some(wire) = connection.recv().await.map_err(io::Error::other)? {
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
            if id <= last_request {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "repeated exec request",
                ));
            }
            last_request = id;
            let result = self.authorized_exec(&connection, fence, id, request).await;
            let reply = result.unwrap_or_else(|error| RemoteFrame::Response {
                id,
                response: RemoteResponse::Error(error),
            });
            connection
                .send(reply.encode().map_err(io::Error::other)?)
                .await
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    async fn authorized_exec(
        &self,
        connection: &ExecConnection,
        fence: OriginFence,
        id: u64,
        request: RemoteRequest,
    ) -> Result<RemoteFrame, RemoteError> {
        let target = fence.target;
        let mut state = self.state.lock().await;
        if target.executor != state.kernel.host() {
            return Err(RemoteError::Unauthorized);
        }
        let workspace = state
            .kernel
            .workspace(target.workspace)
            .cloned()
            .ok_or(RemoteError::Unauthorized)?;
        connection
            .authorize(workspace.id, workspace.generation, AccessMode::Full)
            .map_err(|_| RemoteError::Unauthorized)?;
        let origin = state
            .store
            .observe_exec_origin(target, fence.authority)
            .await
            .map_err(|error| {
                tracing::debug!(%error, "canonical Session does not authorize remote execution");
                RemoteError::Unauthorized
            })?;
        let journal_root = state.profile_root.join("exec-dispatches");
        verify_effect(&fence, &workspace, &origin, &request, self.now())?;
        if super::pty::workspace_identity(&workspace.root).ok() != Some(workspace.identity) {
            return Err(RemoteError::Unauthorized);
        }
        connection
            .authorize(workspace.id, workspace.generation, AccessMode::Full)
            .map_err(|_| RemoteError::Unauthorized)?;
        let epoch = fence.authority.lease_epoch;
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
            state
                .exec_exits
                .register(fence)
                .map_err(|error| RemoteError::from(&error.into()))?;
        }
        let server = state
            .exec_receivers
            .server(&journal_root, workspace.clone(), fence)?;
        let mut managed =
            octoii_sandbox::remote::RemoteExecConnection::new(AuthenticatedExecSession {
                scope_id: target.volume,
                fencing_epoch: epoch,
            });
        let now = self.now();
        if now >= fence.expires_ms {
            return Err(RemoteError::Unauthorized);
        }
        // Grant edits can come from a separate local process during the Hub read.
        connection
            .authorize(workspace.id, workspace.generation, AccessMode::Full)
            .map_err(|_| RemoteError::Unauthorized)?;
        // The inner sandbox checks the exact launch digest and signed approval
        // before making the durable reservation and spawning the child.
        server
            .handle(&mut managed, RemoteFrame::Request { id, request }, now)
            .await
            .map_err(|error| RemoteError::from(&error))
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
        || origin.stopping
    {
        return Err(RemoteError::Unauthorized);
    }
    let key = match request {
        RemoteRequest::StartManaged { key, launch, .. }
            if launch.mode == LaunchMode::Pipes
                && launch.command.program.is_absolute()
                && launch.command.cwd.as_ref() == Some(&workspace.root) =>
        {
            key
        }
        RemoteRequest::Attach { key }
        | RemoteRequest::Poll { key }
        | RemoteRequest::ReadOutput { key, .. } => key,
        _ => return Err(RemoteError::Unauthorized),
    };
    if *key != fence.target.effect_key(fence.authority.lease_epoch) {
        return Err(RemoteError::Unauthorized);
    }
    Gate::authorize_remote_command(
        &origin.proc,
        fence.caller_ceiling,
        matches!(request, RemoteRequest::StartManaged { .. }),
    )
    .map_err(|_| RemoteError::Unauthorized)
}

impl ExecReceivers {
    pub(crate) fn refresh(&mut self) {
        for server in self.0.values_mut() {
            if let Err(error) = server.server.refresh_owned() {
                tracing::warn!(?error, "could not journal remote Proc completion");
            }
        }
    }

    fn server(
        &mut self,
        root: &Path,
        workspace: WorkspaceRegistration,
        fence: OriginFence,
    ) -> Result<&mut Server, RemoteError> {
        let scope = fence.target.volume;
        let epoch = fence.authority.lease_epoch;
        let writer = fence.authority.writer;
        let writer_generation = fence.authority.writer_generation;
        if let Some(current) = self.0.get_mut(&scope) {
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
                self.0.remove(&scope);
            }
        }
        if !self.0.contains_key(&scope) {
            if self.0.len() >= MAX_SCOPES {
                return Err(RemoteError::Capacity);
            }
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
                let executor = LocalExecutor::new(paths, PlatformSandbox::None);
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
            self.0.insert(
                scope,
                ScopeServer {
                    workspace: workspace.clone(),
                    writer,
                    writer_generation,
                    epoch,
                    server,
                },
            );
        }
        let session = self.0.get_mut(&scope).expect("scope was opened");
        if epoch != session.epoch {
            session.server.refresh_owned()?;
            session.server.advance_epoch(epoch)?;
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

    use crate::exec_protocol::ExecAuthority;

    use super::*;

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
        let origin = ExecOrigin {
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
                alias: None,
                session_id: target.session,
                kind: ProcKind::Command,
                spawned_by: None,
                host: target.executor,
                driver: DriverKind::RemoteCommand,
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
                verified_caps: None,
            },
            stopping: false,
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
    }
}
