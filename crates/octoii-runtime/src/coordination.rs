use std::{io, sync::Arc, time::Duration};

use octoii_client::profile::{ScopeAuthority, ScopeVerifier};
use siphon_db::{BlobCap, Scope, ScopeConfig};
use siphon_hub::{
    HubCoordinatedRefStore, HubOperation, HubRefTransport, HubResponse, VerifiedRefSink,
};
use siphon_store::{
    CasOutcome, ChunkId, ChunkStore, DeviceId, Durability, DynRefStore, JournalIdentity, PackStore,
    Permission, PersonalMembership, RefHash, RefStore, RefWatch, ScopeId, SignedRefHead,
    StoreError, WatchFilter,
};
use siphon_tokio::TokioWorkPool;

use crate::{
    Error, HubClient, LocalProfile, LocalScope, Result,
    hub::{HubBlobAccess, HubCredential, unix_millis},
};

pub(crate) type ExecutionScope<R = DynRefStore> =
    Scope<Arc<PackStore>, R, ScopeVerifier, PersonalMembership, TokioWorkPool>;

#[derive(Clone, Copy)]
enum BranchPublication {
    Local,
    Replay(RefHash),
}

impl LocalProfile {
    pub(crate) fn execution_scope(
        &self,
        id: ScopeId,
        hub: Option<&HubClient>,
    ) -> Result<ExecutionScope> {
        self.execution_refs(id, hub, BranchPublication::Local)
    }

    pub(crate) fn detached_rebase_scope(
        &self,
        id: ScopeId,
        hub: &HubClient,
        original: RefHash,
    ) -> Result<ExecutionScope> {
        self.execution_refs(id, Some(hub), BranchPublication::Replay(original))
    }

    fn execution_refs(
        &self,
        id: ScopeId,
        hub: Option<&HubClient>,
        branch: BranchPublication,
    ) -> Result<ExecutionScope> {
        let authority = self.scope_authority(id)?;
        let signing_key = self.sync_signer();
        let local = self.scope(id)?;
        let store = local.reader().chunks().clone();
        let refs = match hub {
            Some(client) => {
                let credential = HubCredential::new(
                    signing_key.clone(),
                    Some(authority.roster.id()?),
                    authority.roster.key_epoch,
                );
                let verifier = authority.verifier.clone();
                let adapter = Arc::new(ExecutionHub {
                    client: client.clone(),
                    credential,
                    local,
                    authority: self.scope_authority(id)?,
                });
                let coordinated = HubCoordinatedRefStore::with_sink(
                    id,
                    ExecutionTransport(adapter.clone()),
                    verifier,
                    adapter,
                );
                DynRefStore::new(ExecutionRefs {
                    coordinated,
                    local: store.clone(),
                    scope: id,
                    writer: self.device_id(),
                    branch,
                })
            }
            None => {
                self.require_local_execution_authority(id)?;
                DynRefStore::new(store.clone())
            }
        };
        Ok(Scope::new(
            authority.into_reader(
                store,
                refs,
                Arc::clone(self.cache()),
                crate::profile::native_target_profile().scope_config(ScopeConfig::new(id)),
            )?,
            signing_key,
            TokioWorkPool::default(),
        ))
    }

    pub(crate) async fn upload_effect_blobs(
        &self,
        scope: &ExecutionScope,
        hub: &HubClient,
        blobs: Vec<siphon_store::ChunkCap>,
    ) -> Result<()> {
        if blobs.is_empty() {
            return Ok(());
        }
        let roster = self.roster(scope.id())?;
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        let snapshot = scope.reader().snapshot().await?;
        let session = hub.hub(scope.id(), &credential).await?;
        let access = HubBlobAccess::new(scope.reader().chunks(), &session);
        for blob in blobs {
            access
                .upload_blob(&BlobCap(blob), snapshot.crypto())
                .await?;
        }
        Ok(())
    }

    pub fn require_local_execution_authority(&self, scope: ScopeId) -> Result<()> {
        let roster = self.roster(scope)?;
        if roster
            .devices
            .values()
            .filter(|device| device.permissions.contains(&Permission::AcquireLease))
            .nth(1)
            .is_some()
        {
            return Err(Error::HubRequired);
        }
        Ok(())
    }
}

struct ExecutionHub {
    client: HubClient,
    credential: HubCredential,
    local: LocalScope,
    authority: ScopeAuthority,
}

struct ExecutionTransport(Arc<ExecutionHub>);

impl HubRefTransport for ExecutionTransport {
    async fn request(
        &self,
        scope: ScopeId,
        operation: HubOperation<'_>,
    ) -> siphon_hub::Result<HubResponse> {
        let hub = self.0.client.hub(scope, &self.0.credential).await?;
        let _pin = if let HubOperation::Cas { expected, next, .. } = operation {
            if let Some(expected) = expected
                && !next.parents.contains(&expected)
            {
                return Err(StoreError::InvalidFormat(
                    "coordinated write must extend the hub head",
                )
                .into());
            }
            let reader = self.0.local.reader();
            let snapshot = reader
                .snapshot_at(Some(next.clone()))
                .await
                .map_err(as_store_error)?;
            let ids = reader
                .reachable_ids(
                    &snapshot,
                    if next.parents.len() > 1 {
                        usize::MAX
                    } else {
                        0
                    },
                )
                .await
                .map_err(as_store_error)?
                .into_iter()
                .collect::<Vec<_>>();
            let pin = reader.chunks().pin_batch(&ids).await?;
            hub.upload(reader.chunks(), &ids)
                .await
                .map_err(as_store_error)?;
            Some(pin)
        } else {
            None
        };
        hub.request(operation).await
    }
}

impl VerifiedRefSink for ExecutionHub {
    async fn has_verified_ref(
        &self,
        scope: ScopeId,
        writer: Option<DeviceId>,
    ) -> siphon_store::Result<bool> {
        let refs = self.local.reader().refs();
        let head = match writer {
            Some(writer) => refs.get_branch_ref(scope, writer).await?,
            None => refs.get_ref(scope).await?,
        };
        Ok(head.is_some())
    }

    async fn persist_verified_ref(&self, head: &SignedRefHead) -> siphon_store::Result<()> {
        let scope = self.local.id();
        let reader = self.local.reader();
        let previous = reader
            .verified_current_head()
            .await
            .map_err(as_store_error)?;
        if previous.as_ref().map(SignedRefHead::hash).transpose()? == Some(head.hash()?) {
            return Ok(());
        }
        let hub = self.client.hub(scope, &self.credential).await?;
        let (_, _pin) = hub
            .receive(
                scope,
                reader.chunks(),
                (&self.authority.verifier, &self.authority.membership),
                head.clone(),
            )
            .await
            .map_err(as_store_error)?;
        if let Some(previous) = previous {
            let current = reader
                .snapshot_at(Some(previous))
                .await
                .map_err(as_store_error)?;
            let next = reader
                .snapshot_at(Some(head.clone()))
                .await
                .map_err(as_store_error)?;
            if reader
                .lowest_common_ancestor(&current, &next)
                .await
                .map_err(as_store_error)?
                != current.commit_cap()
            {
                return Err(StoreError::RollbackAttack);
            }
        }
        persist_authoritative_ref(reader.chunks(), head.clone()).await
    }
}

/// Local branch writes remain available offline; canonical execution uses the shared hub.
struct ExecutionRefs {
    coordinated: HubCoordinatedRefStore<ExecutionTransport, ScopeVerifier, Arc<ExecutionHub>>,
    local: Arc<PackStore>,
    scope: ScopeId,
    writer: DeviceId,
    branch: BranchPublication,
}

impl ExecutionRefs {
    async fn check_branch_replay(
        &self,
        expected: Option<RefHash>,
        next: &SignedRefHead,
    ) -> siphon_store::Result<Option<CasOutcome>> {
        if next.scope_id != self.scope || next.writer != self.writer {
            return Err(StoreError::Unauthorized);
        }
        // Never replace concurrent edits with intents from an older branch.
        if let BranchPublication::Replay(original) = self.branch
            && expected != Some(original)
        {
            let current = self.local.get_branch_ref(self.scope, self.writer).await?;
            return Ok(Some(CasOutcome::Conflict { current }));
        }
        Ok(None)
    }
}

impl RefStore for ExecutionRefs {
    async fn get_ref(&self, scope: ScopeId) -> siphon_store::Result<Option<SignedRefHead>> {
        let current = self.local.get_ref(scope).await?;
        let active = current.and_then(|head| head.lease);
        before_expiry(active, self.writer, self.coordinated.get_ref(scope)).await
    }

    async fn cas_ref(
        &self,
        scope: ScopeId,
        expected: Option<RefHash>,
        next: SignedRefHead,
        durability: Durability,
    ) -> siphon_store::Result<CasOutcome> {
        let current = self.local.get_ref(scope).await?;
        let active = current
            .and_then(|head| head.lease)
            .filter(|lease| lease.epoch == next.epoch)
            .or(next.lease);
        before_expiry(
            active,
            self.writer,
            self.coordinated.cas_ref(scope, expected, next, durability),
        )
        .await
    }

    async fn list_refs(&self) -> siphon_store::Result<Vec<(ScopeId, RefHash)>> {
        self.coordinated.list_refs().await
    }

    fn watch_refs(&self, filter: WatchFilter) -> RefWatch {
        self.local.watch_refs(match filter {
            WatchFilter::All => WatchFilter::Scope(self.scope),
            filter => filter,
        })
    }

    async fn get_branch_ref(
        &self,
        scope: ScopeId,
        writer: DeviceId,
    ) -> siphon_store::Result<Option<SignedRefHead>> {
        self.local.get_branch_ref(scope, writer).await
    }

    async fn cas_branch_ref(
        &self,
        scope: ScopeId,
        expected: Option<RefHash>,
        next: SignedRefHead,
        durability: Durability,
    ) -> siphon_store::Result<CasOutcome> {
        if let Some(conflict) = self.check_branch_replay(expected, &next).await? {
            return Ok(conflict);
        }
        self.local
            .cas_branch_ref(scope, expected, next, durability)
            .await
    }

    async fn publish_in_journal(
        &self,
        journal: &JournalIdentity,
        chunks: &[(ChunkId, bytes::Bytes)],
        expected: Option<RefHash>,
        next: &SignedRefHead,
        durability: Durability,
    ) -> siphon_store::Result<Option<CasOutcome>> {
        if !next.is_detached() {
            return Ok(None);
        }
        if let Some(conflict) = self.check_branch_replay(expected, next).await? {
            return Ok(Some(conflict));
        }
        self.local
            .publish_in_journal(journal, chunks, expected, next, durability)
            .await
    }
}

pub(crate) async fn persist_authoritative_ref(
    store: &Arc<PackStore>,
    head: SignedRefHead,
) -> siphon_store::Result<()> {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || store.observe_authoritative_ref(head))
        .await
        .map_err(io::Error::other)?
}

async fn before_expiry<T>(
    lease: Option<siphon_store::Lease>,
    writer: DeviceId,
    operation: impl Future<Output = siphon_store::Result<T>>,
) -> siphon_store::Result<T> {
    // Keep the coordinated transport future out of Tokio's timeout poll frame.
    let operation = Box::pin(operation);
    let Some(lease) = lease.filter(|lease| lease.owner == writer) else {
        return operation.await;
    };
    let remaining = lease.expires_at.physical_ms.saturating_sub(unix_millis()?);
    if remaining == 0 {
        return operation.await;
    }
    tokio::time::timeout(Duration::from_millis(remaining), operation)
        .await
        .map_err(|_| StoreError::fenced(None))?
}

fn as_store_error(error: impl Into<Error>) -> StoreError {
    match error.into() {
        Error::Store(error) | Error::Db(siphon_db::DbError::Store(error)) => error,
        Error::Hub(error) => error.into(),
        error => io::Error::other(error).into(),
    }
}
