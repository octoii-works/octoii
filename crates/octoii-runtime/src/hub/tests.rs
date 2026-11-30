use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use siphon_durable::Clock;
use siphon_hub::{HubRosterCheckpoint, PublicRelayCx, ReachabilityGcConfig, SyncHubHandler};
use siphon_store::{ChunkId, MemStore, PersonalVerifier, ScopeId, StoreError};
use siphon_tokio::TokioClock;
use tokio::{net::TcpListener, sync::Mutex};

use crate::LocalProfile;

use super::{
    AUDIENCE_REQUEST, HubReply, HubRequest, HubRequestOperation, new_audience, read_hub_message,
    write_hub_message,
};

pub(crate) struct TestHub {
    audience: [u8; 32],
    scopes: BTreeMap<ScopeId, TestScope>,
    clock: TokioClock,
}

struct TestScope {
    chunks: Arc<MemStore>,
    handler: Mutex<SyncHubHandler<Arc<MemStore>, PersonalVerifier>>,
}

impl TestHub {
    pub(crate) fn provision(profile: &LocalProfile) -> crate::Result<Self> {
        let authority = VerifyingKey::from_bytes(&profile.authority_id().0)
            .map_err(|_| crate::Error::InvalidIdentity)?;
        let audience = new_audience();
        let mut scopes = BTreeMap::new();
        for roster in profile.current_rosters()? {
            let id = roster.scope_id;
            let mut verifier = PersonalVerifier::new(authority);
            for entry in profile.peer_roster_history(id)? {
                verifier.install_roster(entry)?;
            }
            let chunks = Arc::new(MemStore::new());
            let context = PublicRelayCx::new(id, audience, 30_000, 65_536);
            let handler = SyncHubHandler::new(context, Arc::clone(&chunks), verifier);
            scopes.insert(
                id,
                TestScope {
                    chunks,
                    handler: Mutex::new(handler),
                },
            );
        }
        Ok(Self {
            audience,
            scopes,
            clock: profile.clock(),
        })
    }

    pub(crate) fn store(&self, scope: ScopeId) -> &Arc<MemStore> {
        &self.scopes[&scope].chunks
    }

    pub(crate) async fn restore_gc_cutoff(
        &self,
        profile: &LocalProfile,
        scope: ScopeId,
        cutoff_ms: u64,
    ) -> crate::Result<()> {
        let authority = VerifyingKey::from_bytes(&profile.authority_id().0)
            .map_err(|_| crate::Error::InvalidIdentity)?;
        let mut verifier = PersonalVerifier::new(authority);
        for roster in profile.peer_roster_history(scope)? {
            verifier.install_roster(roster)?;
        }
        let context = PublicRelayCx::new(scope, self.audience, 30_000, 65_536)
            .with_reachability_gc(ReachabilityGcConfig {
                grace_ms: NonZeroU64::new(31_000).unwrap(),
                publication_cutoff_ms: Some(cutoff_ms),
            })?;
        let stored = &self.scopes[&scope];
        *stored.handler.lock().await =
            SyncHubHandler::new(context, Arc::clone(&stored.chunks), verifier);
        Ok(())
    }

    async fn reply(&self, body: Bytes) -> siphon_store::Result<Bytes> {
        if body == AUDIENCE_REQUEST {
            return Ok(Bytes::copy_from_slice(&self.audience));
        }
        let signed = HubRequest::decode(&body)?;
        let result = match (
            self.scopes.get(&signed.request.scope_id),
            signed.operation(),
        ) {
            (Some(scope), HubRequestOperation::Relay(operation)) => {
                scope
                    .handler
                    .lock()
                    .await
                    .handle(
                        &signed.request,
                        operation,
                        self.clock.now_ms(),
                        &TestCheckpoint,
                    )
                    .await
            }
            (Some(_), HubRequestOperation::Reachability(_)) => {
                Err(siphon_hub::HubError::GcDisabled)
            }
            (None, _) => Err(StoreError::Unauthorized.into()),
        };
        HubReply::encode(signed.request.nonce, result)
    }
}

struct TestCheckpoint;

impl HubRosterCheckpoint for TestCheckpoint {
    async fn advance_roster(&self, _: ScopeId, _: ChunkId, _: ChunkId) -> siphon_hub::Result<()> {
        Ok(())
    }
}

pub(crate) async fn serve_sync_tcp(
    listener: TcpListener,
    hub: &TestHub,
) -> siphon_store::Result<()> {
    let mut clients = FuturesUnordered::new();
    loop {
        tokio::select! {
            _ = clients.next(), if !clients.is_empty() => {}
            incoming = listener.accept() => {
                let (mut socket, _) = incoming?;
                socket.set_nodelay(true)?;
                clients.push(async move {
                    while let Some(body) = read_hub_message(&mut socket).await? {
                        write_hub_message(&mut socket, hub.reply(body).await?).await?;
                    }
                    Ok::<_, StoreError>(())
                });
            }
        }
    }
}
