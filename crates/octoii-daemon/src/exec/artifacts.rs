//! Read large artifacts through the authenticated execution tunnel.

use crate::error::DaemonError;
use std::io;

use bytes::Bytes;
use octoii_core::{ArtifactPointer, HostId};
use serde::{Deserialize, Serialize};

use super::*;
use crate::peer_mesh::transport::ExecConnection;

pub(crate) const FETCH_TAG: &[u8] = b"octoii/exec/v1/artifact\0";
const FETCH_LIMIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Request {
    session: SessionId,
    digest: [u8; 32],
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Data(Bytes),
    Unavailable,
}

#[derive(Eq, PartialEq)]
struct ArtifactScope {
    session_workspace: Option<WorkspaceId>,
    checkout: Option<WorkspaceRegistration>,
}

pub(super) async fn verify_workspace_identity(workspace: &WorkspaceRegistration) -> Result<()> {
    let root = workspace.root.clone();
    let identity = workspace.identity;
    let current = tokio::task::spawn_blocking(move || {
        crate::platform::workspace::workspace_identity(&root).ok()
    })
    .await
    .map_err(host_error)?;
    if current != Some(identity) {
        return Err(GateError::StaleWorkspace.into());
    }
    Ok(())
}

impl ProcManager {
    pub(super) async fn read_artifact(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
        host: Option<ProcHost>,
        digest: [u8; 32],
    ) -> Result<SyscallReply> {
        let host = match host {
            Some(ProcHost::Id(host)) => host,
            Some(ProcHost::Name(name)) => self
                .exec_endpoint()
                .ok_or(GateError::UnknownHost)?
                .resolve(&name)
                .map_err(|_| GateError::UnknownHost)?,
            None => self.kernel.host(),
        };
        let (session, pointer, scope) =
            self.find_artifact(principal, session, host, digest).await?;
        if let Some(workspace) = &scope.checkout {
            self.state.ensure_policy_workspace(workspace).await?;
        }
        self.check_artifact_scope(principal, session, &scope)?;
        self.check_artifact_policy(&scope)?;

        if let Some(bytes) = self.store.artifact_bytes(pointer).await? {
            self.recheck_artifact(principal, session, pointer, &scope)
                .await?;
            return Ok(SyscallReply::ArtifactData(bytes));
        }
        if pointer.origin == self.kernel.host() {
            return Err(unavailable());
        }
        self.check_artifact_scope(principal, session, &scope)?;

        let endpoint = self.exec_endpoint().ok_or(GateError::UnknownHost)?;
        let receive = async {
            let mut connection = endpoint.dial(pointer.origin).await.map_err(host_error)?;
            let mut request = FETCH_TAG.to_vec();
            request.extend(postcard::to_stdvec(&Request { session, digest }).map_err(host_error)?);
            connection
                .send(Bytes::from(request))
                .await
                .map_err(host_error)?;
            let wire = connection
                .recv()
                .await
                .map_err(host_error)?
                .ok_or_else(unavailable)?;
            if wire.len() > ArtifactPointer::MAX_BYTES + 64 {
                return Err(unavailable());
            }
            match postcard::from_bytes(&wire).map_err(host_error)? {
                Reply::Data(bytes) => Ok(bytes),
                Reply::Unavailable => Err(unavailable()),
            }
        };
        let bytes = tokio::time::timeout(FETCH_LIMIT, receive)
            .await
            .map_err(host_error)??;

        self.recheck_artifact(principal, session, pointer, &scope)
            .await?;
        self.store.cache_artifact(pointer, &bytes).await?;
        self.recheck_artifact(principal, session, pointer, &scope)
            .await?;
        Ok(SyscallReply::ArtifactData(bytes.to_vec()))
    }

    pub(crate) async fn serve_artifact(
        &self,
        mut connection: ExecConnection,
        query: &[u8],
    ) -> io::Result<()> {
        if query.len() > 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid artifact query",
            ));
        }
        let request: Request = postcard::from_bytes(query).map_err(io::Error::other)?;
        let reply = match self.authorized_artifact(&connection, request).await {
            Ok(bytes) => Reply::Data(bytes.into()),
            Err(_) => Reply::Unavailable,
        };
        let reply = postcard::to_stdvec(&reply).map_err(io::Error::other)?;
        tokio::time::timeout(FETCH_LIMIT, async {
            connection
                .send(reply.into())
                .await
                .map_err(io::Error::other)?;
            // Keep the session alive until the requester has read the response
            // and closed. Dropping the last connection handle can discard a
            // buffered QUIC write.
            let _ = connection.recv().await;
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn authorized_artifact(
        &self,
        connection: &ExecConnection,
        request: Request,
    ) -> Result<Vec<u8>> {
        let scope = self.artifact_scope(request.session);
        let workspace = scope.checkout.as_ref().ok_or(GateError::Unauthorized)?;
        let authorize_peer = || {
            connection
                .authorize(
                    workspace.id,
                    workspace.generation,
                    octoii_core::AccessMode::ReadOnly,
                )
                .map_err(host_error)
        };
        authorize_peer()?;
        verify_workspace_identity(workspace).await?;
        self.state.ensure_policy_workspace(workspace).await?;
        authorize_peer()?;
        if self.artifact_scope(request.session) != scope {
            return Err(GateError::StaleWorkspace.into());
        }
        self.check_artifact_policy(&scope)?;
        let manifest = self
            .store
            .artifact_manifest(request.session, request.digest, false)
            .await?
            .ok_or_else(unavailable)?;
        if manifest.pointer.origin != self.kernel.host() {
            return Err(unavailable());
        }
        if self.artifact_scope(request.session) != scope
            || self.kernel.proc(manifest.owner)?.session_id != request.session
        {
            return Err(GateError::Unauthorized.into());
        }
        let bytes = self
            .store
            .artifact_bytes(manifest.pointer)
            .await?
            .ok_or_else(unavailable)?;
        let current = self
            .store
            .artifact_manifest(request.session, request.digest, false)
            .await?;
        verify_workspace_identity(workspace).await?;
        authorize_peer()?;
        if self.artifact_scope(request.session) != scope
            || self.kernel.proc(manifest.owner)?.session_id != request.session
            || current.is_none_or(|entry| {
                entry.owner != manifest.owner || entry.pointer != manifest.pointer
            })
        {
            return Err(GateError::Unauthorized.into());
        }
        self.check_artifact_policy(&scope)?;
        Ok(bytes)
    }

    fn artifact_scope(&self, session: SessionId) -> ArtifactScope {
        self.kernel.inspect(|kernel| {
            let session_workspace = kernel.session(session).map(|row| row.workspace);
            let checkout = session_workspace
                .and_then(|workspace| kernel.workspace(workspace))
                .cloned();
            ArtifactScope {
                session_workspace,
                checkout,
            }
        })
    }

    fn check_artifact_scope(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        scope: &ArtifactScope,
    ) -> Result<()> {
        self.kernel
            .authorize(principal, Operation::ReadArtifact(session), self.now())?;
        if self.artifact_scope(session) != *scope {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }

    fn check_artifact_policy(&self, scope: &ArtifactScope) -> Result<()> {
        let policy = match &scope.checkout {
            Some(workspace) => self.state.workspace_policy(workspace)?,
            None => self.state.config.policies(None)?,
        };
        policy.check_tool("proc.read", &[])
    }

    async fn recheck_artifact(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        pointer: ArtifactPointer,
        scope: &ArtifactScope,
    ) -> Result<()> {
        let manifest = self
            .store
            .artifact_manifest(session, pointer.digest, scope.session_workspace.is_none())
            .await?;
        self.check_artifact_scope(principal, session, scope)?;
        self.check_artifact_policy(scope)?;
        if manifest.is_none_or(|row| row.pointer != pointer) {
            return Err(unavailable());
        }
        Ok(())
    }

    async fn find_artifact(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
        host: HostId,
        digest: [u8; 32],
    ) -> Result<(SessionId, ArtifactPointer, ArtifactScope)> {
        let sessions = if let Some(session) = session {
            vec![session]
        } else if let Some(claims) = principal.proc_claims() {
            vec![claims.session]
        } else {
            self.kernel
                .sessions()
                .map(|session| session.id)
                .chain(self.store.artifact_replica_sessions().await?)
                .collect()
        };
        for session in sessions {
            if self
                .kernel
                .authorize(principal, Operation::ReadArtifact(session), self.now())
                .is_err()
            {
                continue;
            }
            let scope = self.artifact_scope(session);
            if let Some(manifest) = self
                .store
                .artifact_manifest(session, digest, scope.session_workspace.is_none())
                .await?
                && manifest.pointer.origin == host
            {
                self.check_artifact_scope(principal, session, &scope)?;
                return Ok((session, manifest.pointer, scope));
            }
        }
        Err(unavailable())
    }
}

fn unavailable() -> DaemonError {
    GateError::InvalidRequest("artifact unavailable for this host and Session".into()).into()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) async fn verified_peer_transfer(
        origin: &Rc<ProcManager>,
        receiver: &ProcManager,
        endpoint: &crate::peer_mesh::transport::ExecEndpoint,
        session: SessionId,
    ) {
        let content = "oversized output\n".repeat(5000);
        let pointer = {
            let mut state = ExecContext::clone(&origin.state);
            let (proc, delta) = state
                .kernel
                .stage(|next| {
                    let proc = next
                        .begin_execution(
                            &CallerPrincipal::human_root(),
                            ExecutorEntrance::Spawn(session),
                            SpawnRequest {
                                program: "/bin/true".into(),
                                ..SpawnRequest::default()
                            },
                            DriverAdmission::native_pty(),
                            ProcId([0x50; 16]),
                            origin.now(),
                        )
                        .unwrap();
                    Ok(proc)
                })
                .unwrap();
            state.publish(delta).await.unwrap();
            state
                .store
                .save_tool_artifact(&state.kernel.proc(proc.instance).unwrap(), &content)
                .await
                .unwrap()
                .content
        };

        let server = tokio::task::spawn_local({
            let origin = origin.clone();
            let endpoint = endpoint.clone();
            async move {
                origin
                    .receive_exec(endpoint.accept().await.unwrap())
                    .await
                    .unwrap();
            }
        });
        let human = CallerPrincipal::human_root();
        let fetch = || {
            receiver.call(
                &human,
                Syscall::ReadArtifact {
                    session: Some(session),
                    host: Some(ProcHost::Id(pointer.origin)),
                    digest: pointer.digest,
                },
            )
        };
        let SyscallReply::ArtifactData(bytes) = fetch().await.unwrap() else {
            panic!("expected artifact bytes");
        };
        assert_eq!(bytes, content.as_bytes());
        server.await.unwrap();
        // The serving stream closed. A second read is satisfied by the verified cache.
        let SyscallReply::ArtifactData(cached) = fetch().await.unwrap() else {
            panic!("expected cached artifact");
        };
        assert_eq!(cached, bytes);
    }
}
