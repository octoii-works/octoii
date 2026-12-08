//! Read large artifacts through the authenticated execution tunnel.

use crate::error::DaemonError;
use std::io;

use bytes::Bytes;
use octoii_core::{ArtifactPointer, HostId};
use serde::{Deserialize, Serialize};

use super::*;
use crate::exec_peer::ExecConnection;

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

impl ProcManager {
    pub(super) async fn read_artifact(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
        host: Option<ProcHost>,
        digest: [u8; 32],
    ) -> Result<SyscallReply> {
        let (session, pointer) = {
            let state = self.state.lock().await;
            let host = match host {
                Some(ProcHost::Id(host)) => host,
                Some(ProcHost::Name(name)) => self
                    .exec_endpoint()
                    .ok_or(GateError::UnknownHost)?
                    .resolve(&name)
                    .map_err(|_| GateError::UnknownHost)?,
                None => state.kernel.host(),
            };
            state
                .find_artifact(principal, session, host, digest, self.now())
                .await?
        };

        {
            let state = self.state.lock().await;
            state
                .kernel
                .authorize(principal, Operation::ReadArtifact(session), self.now())?;
            if let Some(bytes) = state.store.artifact_bytes(pointer)? {
                return Ok(SyscallReply::ArtifactData(bytes));
            }
            if pointer.origin == state.kernel.host() {
                return Err(unavailable());
            }
        }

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

        let state = self.state.lock().await;
        state
            .kernel
            .authorize(principal, Operation::ReadArtifact(session), self.now())?;
        state.store.cache_artifact(pointer, &bytes)?;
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
        if let Some(bytes) = self
            .browser_capture_for_peer(connection, request.session, request.digest)
            .await?
        {
            return Ok(bytes);
        }
        let state = self.state.lock().await;
        let workspace = state
            .kernel
            .session(request.session)
            .and_then(|session| state.kernel.workspace(session.workspace))
            .ok_or(GateError::Unauthorized)?;
        connection
            .authorize(
                workspace.id,
                workspace.generation,
                octoii_core::AccessMode::ReadOnly,
            )
            .map_err(host_error)?;
        if pty::workspace_identity(&workspace.root).ok() != Some(workspace.identity) {
            return Err(GateError::StaleWorkspace.into());
        }
        let manifest = state
            .store
            .artifact_manifest(request.session, request.digest, false)
            .await?
            .ok_or_else(unavailable)?;
        if manifest.pointer.origin != state.kernel.host() {
            return Err(unavailable());
        }
        let owner = state.kernel.proc(manifest.owner)?;
        if owner.session_id != request.session {
            return Err(GateError::Unauthorized.into());
        }
        let bytes = state
            .store
            .artifact_bytes(manifest.pointer)?
            .ok_or_else(unavailable)?;
        connection
            .authorize(
                workspace.id,
                workspace.generation,
                octoii_core::AccessMode::ReadOnly,
            )
            .map_err(host_error)?;
        Ok(bytes)
    }
}

impl State {
    async fn find_artifact(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
        host: HostId,
        digest: [u8; 32],
        now: u64,
    ) -> Result<(SessionId, ArtifactPointer)> {
        let sessions = if let Some(session) = session {
            vec![session]
        } else if let Some(claims) = principal.proc_claims() {
            vec![claims.session]
        } else {
            self.kernel
                .sessions()
                .map(|session| session.id)
                .chain(self.store.artifact_replica_sessions())
                .collect()
        };
        for session in sessions {
            if self
                .kernel
                .authorize(principal, Operation::ReadArtifact(session), now)
                .is_err()
            {
                continue;
            }
            let replica = self.kernel.session(session).is_none();
            if let Some(manifest) = self
                .store
                .artifact_manifest(session, digest, replica)
                .await?
                && manifest.pointer.origin == host
            {
                return Ok((session, manifest.pointer));
            }
        }
        Err(unavailable())
    }
}

fn unavailable() -> DaemonError {
    GateError::InvalidRequest("artifact unavailable for this host and Session".into()).into()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) async fn verified_peer_transfer(
        origin: &Rc<ProcManager>,
        receiver: &ProcManager,
        endpoint: &crate::exec_peer::ExecEndpoint,
        session: SessionId,
    ) {
        let content = "oversized output\n".repeat(5000);
        let pointer = {
            let mut state = origin.state.lock().await;
            let prior = state.kernel.snapshot();
            let mut next = state.kernel.clone();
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
            state.publish(&prior, next).await.unwrap();
            state
                .store
                .save_tool_artifact(state.kernel.proc(proc.instance).unwrap(), &content)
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
