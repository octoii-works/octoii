use crate::{
    HubClient,
    hub::{HubBlobAccess, HubCredential},
    storage_gc::blob_references,
};
use bytes::Bytes;
use octoii_client::profile::ScopeAuthority;
use octoii_core::catalog::catalog_policies;
use octoii_core::memory::{memory_policies, memory_scope_id};
use octoii_core::schema::{artifact_key, decode, thread_policies};
use octoii_core::secrets::secrets_policies;
use octoii_core::view::ArtifactManifest;
use siphon_db::{BlobCap, BlobStore, DbError, MergePolicies, ScopeSnapshot};
use siphon_durable::{DetachedPost, read_detached_inbox, rebase_detached_inbox};
use siphon_hub::{HubError, HubOperation, HubResponse};
use siphon_store::{
    ChunkStore, Durability, E2eeError, HlcTimestamp, Permission, SignedRefHead, StoreError,
};

use crate::{Error, ExecutionScope, LocalProfile, LocalScope, Result};

pub fn sync_client(endpoint: &str) -> Result<HubClient> {
    use octoii_client::SyncEndpoint;

    match endpoint.parse().map_err(|_| Error::InvalidSyncEndpoint)? {
        SyncEndpoint::Tcp(address) => Ok(HubClient::tcp(address)),
        SyncEndpoint::Http(url) => Ok(HubClient::http(url)),
        SyncEndpoint::WebSocket(url) => Ok(HubClient::websocket(url)),
    }
}

impl LocalProfile {
    pub async fn sync(&self, client: &HubClient) -> Result<()> {
        self.refresh_tunnel_roster()?;
        self.publish_hub_rosters(client).await?;
        self.sync_scope(client, &self.catalog(), &catalog_policies())
            .await?;
        let memory = self.scope(memory_scope_id(self.authority_id()))?;
        self.sync_scope(client, &memory, &memory_policies()).await?;
        let secrets = self.secrets()?;
        self.sync_scope(client, &secrets, &secrets_policies())
            .await?;
        for roster in self.current_rosters()? {
            if [self.catalog().id(), memory.id(), secrets.id()].contains(&roster.scope_id) {
                continue;
            }
            let scope = self.scope(roster.scope_id)?;
            self.sync_scope(client, &scope, &thread_policies()).await?;
        }
        Ok(())
    }

    pub(crate) async fn sync_secrets(&self, client: &HubClient) -> Result<()> {
        self.sync_scope(client, &self.secrets()?, &secrets_policies())
            .await
    }

    /// Advance provisioned hubs with each signed extension from the installed roster.
    pub async fn publish_hub_rosters(&self, client: &HubClient) -> Result<()> {
        for roster in self.current_rosters()? {
            let history = self.peer_roster_history(roster.scope_id)?;
            let mut remaining = history.as_slice();
            let mut installed = None;
            while let Some((candidate, earlier)) = remaining.split_last() {
                let permissions = candidate
                    .devices
                    .get(&self.device_id())
                    .map(|device| &device.permissions);
                if permissions.is_some_and(|permissions| permissions.contains(&Permission::Read)) {
                    let credential = HubCredential::new(
                        self.sync_signer(),
                        Some(candidate.id()?),
                        candidate.key_epoch,
                    );
                    let session = client.hub(roster.scope_id, &credential).await?;
                    match session.request(HubOperation::Head).await {
                        Ok(HubResponse::Head(_)) => {
                            installed = Some(candidate);
                            break;
                        }
                        Err(siphon_hub::HubError::Store(StoreError::Unauthorized)) => {}
                        Err(error) => return Err(error.into()),
                        Ok(_) => {
                            return Err(
                                StoreError::InvalidFormat("expected Hub head response").into()
                            );
                        }
                    }
                }
                remaining = earlier;
            }
            let mut previous = installed.ok_or(StoreError::Unauthorized)?;
            for next in &history[remaining.len()..] {
                let credential = HubCredential::new(
                    self.sync_signer(),
                    Some(previous.id()?),
                    previous.key_epoch,
                );
                let session = client.hub(roster.scope_id, &credential).await?;
                match session
                    .request(HubOperation::PublishRoster { roster: next })
                    .await?
                {
                    HubResponse::Roster(id) if id == next.id()? => previous = next,
                    _ => return Err(StoreError::IntegrityMismatch.into()),
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn route_signal(
        &self,
        signal: siphon_durable::RoutedSignal,
        hub: Option<&HubClient>,
    ) -> Result<()> {
        let target = signal.target;
        let target_summary = self.thread(&hex::encode(target.0)).await?;
        // Settlement is cross-thread read access. Recheck the live relationship
        // when the durable outbox delivers the subscription or its result.
        match signal.topic.as_ref() {
            octoii_core::agent::SETTLEMENT_SUBSCRIPTION_TOPIC => {
                let update: octoii_core::agent::SettlementUpdate = decode(&signal.payload)?;
                let subscriber = self.thread_metadata(update.subscriber()).await?;
                if update.subscriber() == target
                    || !crate::threads::may_read_thread(&subscriber, &target_summary)
                {
                    return Ok(());
                }
            }
            octoii_core::agent::THREAD_SETTLED_TOPIC => {
                let reply = octoii_core::agent::ChildSettlement::decode(&signal.payload)?;
                let subscriber = self.thread_metadata(target).await?;
                let observed = self.thread(&hex::encode(reply.child.0)).await?;
                if !crate::threads::may_read_thread(&subscriber, &observed) {
                    return Ok(());
                }
            }
            _ => {}
        }
        let item = octoii_core::agent::InboxItem::Signal(
            octoii_core::agent::InboxSignal::from_routed(&signal)?,
        );
        let local = self.scope(target)?;
        match hub {
            Some(client) => {
                self.sync_scope(client, &local, &thread_policies()).await?;
                let scope = self.execution_scope(target, Some(client))?;
                octoii_core::agent::submit_inbox(&scope, self.timestamp(), &item).await?;
                let authority = self.scope_authority(target)?;
                let credential = HubCredential::new(
                    self.sync_signer(),
                    Some(authority.roster.id()?),
                    authority.roster.key_epoch,
                );
                client
                    .publish_proposal(self, &local, &credential, &authority)
                    .await?;
            }
            None => {
                octoii_core::agent::submit_inbox(&local, self.timestamp(), &item).await?;
            }
        }
        Ok(())
    }

    fn sync_scope<'a>(
        &'a self,
        client: &'a HubClient,
        scope: &'a LocalScope,
        policies: &'a MergePolicies,
    ) -> impl Future<Output = Result<()>> + 'a {
        // Keep the transfer state out of the profile sync frame as it visits each scope.
        Box::pin(async move {
            let authority = self.scope_authority(scope.id())?;
            let roster = &authority.roster;
            let credential =
                HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
            let snapshot = scope.reader().snapshot().await?;
            client
                .sync_scope_with_blobs(
                    scope,
                    &credential,
                    &authority,
                    self.commit_time(&snapshot)?,
                    policies,
                )
                .await?;
            client
                .publish_proposal(self, scope, &credential, &authority)
                .await?;
            let snapshot = scope.reader().snapshot().await?;
            if snapshot.head().and_then(|h| h.lease).is_some_and(|lease| {
                lease.owner == self.device_id() && self.timestamp() < lease.expires_at
            }) {
                let coordinated = self.execution_scope(scope.id(), Some(client))?;
                self.merge_thread_proposals(&coordinated, client).await?;
            }
            Ok(())
        })
    }

    pub(crate) async fn has_unmerged_proposals(
        &self,
        scope: &LocalScope,
        client: &HubClient,
    ) -> Result<bool> {
        let authority = self.scope_authority(scope.id())?;
        let roster = &authority.roster;
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        client
            .has_unmerged_proposals(scope, &credential, &authority)
            .await
    }

    pub(crate) async fn merge_thread_proposals(
        &self,
        scope: &ExecutionScope,
        client: &HubClient,
    ) -> Result<()> {
        let authority = self.scope_authority(scope.id())?;
        let roster = &authority.roster;
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        let snapshot = scope.reader().snapshot().await?;
        client
            .drain_proposals(scope, &credential, &authority, self.commit_time(&snapshot)?)
            .await
    }

    pub async fn read_artifact_file(
        &self,
        thread: &str,
        artifact: &str,
        path: &str,
        range: (u64, usize),
        hub: Option<&HubClient>,
    ) -> Result<Bytes> {
        let scope = self.scope(self.thread(thread).await?.scope_id)?;
        let snapshot = scope.reader().snapshot().await?;
        let manifest = scope
            .reader()
            .get(&snapshot, &artifact_key(artifact))
            .await?
            .ok_or_else(|| Error::UnknownArtifact(artifact.into()))?;
        let manifest: ArtifactManifest = decode(manifest.as_ref())?;
        let file = manifest
            .files
            .get(path)
            .ok_or_else(|| Error::UnknownArtifactFile(path.into()))?;
        self.read_blob_range(scope.id(), &BlobCap(file.blob.clone()), range, hub)
            .await
    }

    pub async fn read_blob_range(
        &self,
        scope_id: siphon_store::ScopeId,
        cap: &BlobCap,
        range: (u64, usize),
        hub: Option<&HubClient>,
    ) -> Result<Bytes> {
        let scope = self.scope(scope_id)?;
        let (offset, limit) = range;
        let authority = self.scope_authority(scope.id())?;
        let roster = &authority.roster;
        let epochs = (0..=roster.key_epoch).rev();
        let mut previous_error = DbError::Store(StoreError::E2ee(E2eeError::DecryptionFailed));
        for epoch in epochs {
            let Ok(crypto) = authority.crypto(epoch) else {
                continue;
            };
            let store = BlobStore::new(scope.reader().chunks(), &crypto);
            match store.read_range(cap, offset, limit).await {
                Ok(bytes) => return Ok(bytes),
                Err(DbError::Store(StoreError::MissingChunk(id))) => {
                    let hub = hub.ok_or(StoreError::MissingChunk(id))?;
                    let credential = HubCredential::new(
                        self.sync_signer(),
                        Some(roster.id()?),
                        roster.key_epoch,
                    );
                    let session = hub.hub(scope.id(), &credential).await?;
                    let access = HubBlobAccess::new(scope.reader().chunks(), &session);
                    match access.read_blob_range(cap, &crypto, offset, limit).await {
                        Ok(bytes) => return Ok(bytes),
                        Err(Error::Db(error)) if wrong_epoch(&error) => previous_error = error,
                        Err(error) => return Err(error),
                    }
                }
                Err(error) if wrong_epoch(&error) => previous_error = error,
                Err(error) => return Err(error.into()),
            }
        }
        Err(previous_error.into())
    }
}

pub(crate) fn wrong_epoch(error: &DbError) -> bool {
    matches!(
        error,
        DbError::Store(
            StoreError::E2ee(E2eeError::DecryptionFailed | E2eeError::KeyCommitmentMismatch)
                | StoreError::IntegrityMismatch
        )
    )
}

impl HubClient {
    /// Publish blobs referenced by the exact outgoing Siphon snapshot.
    async fn sync_scope_with_blobs(
        &self,
        scope: &LocalScope,
        credential: &HubCredential,
        authority: &ScopeAuthority,
        merge_at: HlcTimestamp,
        policies: &MergePolicies,
    ) -> Result<()> {
        let hub = self.hub(scope.id(), credential).await?;
        let remote = hub.head().await?;
        let remote_hash = remote.as_ref().map(SignedRefHead::hash).transpose()?;
        let local = scope.reader().snapshot().await?;
        if local.ref_hash() == remote_hash {
            return Ok(());
        }
        if let Some(head) = remote {
            import_hub_head(&hub, scope, authority, head, merge_at, policies).await?;
        }
        let local = scope.reader().snapshot().await?;
        if local.ref_hash() == remote_hash {
            return Ok(());
        }
        let head = local
            .head()
            .ok_or(StoreError::InvalidFormat("scope head vanished"))?;
        let ids: Vec<_> = scope
            .reader()
            .reachable_ids(&local, usize::MAX)
            .await?
            .into_iter()
            .collect();
        let _pin = scope.reader().chunks().pin_batch(&ids).await?;
        let blob_caps = blob_references(scope, &local).await?;
        if !blob_caps.is_empty() {
            let access = HubBlobAccess::new(scope.reader().chunks(), &hub);
            for cap in blob_caps {
                upload_retained_blob(&access, &cap, &local, authority).await?;
            }
        }
        hub.upload(scope.reader().chunks(), &ids).await?;
        hub.cas(remote_hash, head).await
    }
    /// Upload the local signer's detached proposal without modifying the hub lease.
    async fn publish_proposal(
        &self,
        profile: &LocalProfile,
        scope: &LocalScope,
        credential: &HubCredential,
        authority: &ScopeAuthority,
    ) -> Result<()> {
        let proposal = scope.reader().snapshot_non_fenced(scope.writer()).await?;
        let Some(head) = proposal.head().filter(|h| h.is_detached()) else {
            return Ok(());
        };
        let hub = self.hub(scope.id(), credential).await?;
        match upload_proposal(&hub, scope, authority, &proposal, head).await {
            Err(Error::Hub(HubError::GcPublicationFenced { cutoff_ms })) => {
                let now = crate::hub::unix_millis()?;
                if now <= cutoff_ms {
                    return Err(HubError::GcPublicationFenced { cutoff_ms }.into());
                }
                let reader = scope.reader();
                let intents = read_detached_inbox(reader, &proposal).await?;
                let guarded = profile.detached_rebase_scope(scope.id(), self, head.hash()?)?;
                if let DetachedPost::Queued(rebased) =
                    rebase_detached_inbox(&guarded, &intents, now).await?
                {
                    let proposal = reader.snapshot_at(Some(rebased.head.clone())).await?;
                    upload_proposal(&hub, scope, authority, &proposal, &rebased.head).await?;
                }
                Ok(())
            }
            result => result,
        }
    }

    /// Only a current lease holder can incorporate authenticated branch proposals.
    async fn drain_proposals(
        &self,
        scope: &ExecutionScope,
        credential: &HubCredential,
        authority: &ScopeAuthority,
        at: HlcTimestamp,
    ) -> Result<()> {
        let hub = self.hub(scope.id(), credential).await?;
        for &writer in authority.roster.devices.keys() {
            let Some(head) = hub.branch(writer).await? else {
                continue;
            };
            let current = scope.reader().snapshot().await?;
            if !current
                .head()
                .and_then(|h| h.lease)
                .is_some_and(|lease| lease.owner == scope.writer() && at < lease.expires_at)
            {
                break;
            }
            let (verified, _pin) = hub
                .receive(
                    scope.id(),
                    scope.reader().chunks(),
                    (&authority.verifier, &authority.membership),
                    head,
                )
                .await?;
            let epoch = current
                .head()
                .ok_or_else(|| StoreError::fenced(None))?
                .epoch;
            let now = crate::hub::unix_millis()?;
            siphon_durable::drain_detached_inbox(scope, verified, epoch, now).await?;
        }
        Ok(())
    }

    /// Inspect signed proposals against Siphon's verified commit ancestry.
    async fn has_unmerged_proposals(
        &self,
        scope: &LocalScope,
        credential: &HubCredential,
        authority: &ScopeAuthority,
    ) -> Result<bool> {
        let reader = scope.reader();
        let local = reader.snapshot().await?;
        let hub = self.hub(scope.id(), credential).await?;
        for &writer in authority.roster.devices.keys() {
            let Some(head) = hub.branch(writer).await? else {
                continue;
            };
            let unmerged = async |head| {
                let proposal = reader.snapshot_at(Some(head)).await?;
                Ok::<_, DbError>(
                    reader.lowest_common_ancestor(&local, &proposal).await?
                        != proposal.commit_cap(),
                )
            };
            let pending = match unmerged(head.clone()).await {
                Err(DbError::Store(StoreError::MissingChunk(_))) => {
                    let (verified, _pin) = hub
                        .receive(
                            scope.id(),
                            reader.chunks(),
                            (&authority.verifier, &authority.membership),
                            head,
                        )
                        .await?;
                    unmerged(verified).await?
                }
                result => result?,
            };
            if pending {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

async fn import_hub_head(
    hub: &crate::hub::HubSession,
    scope: &LocalScope,
    authority: &ScopeAuthority,
    head: SignedRefHead,
    mut at: HlcTimestamp,
    policies: &MergePolicies,
) -> Result<()> {
    let reader = scope.reader();
    let local = reader.snapshot().await?;
    if local.ref_hash() == Some(head.hash()?) {
        return Ok(());
    }
    if let Some(local) = local.head()
        && at <= local.hlc
    {
        at.observe(local.hlc, at.physical_ms)?;
    }
    if at <= head.hlc {
        at.observe(head.hlc, at.physical_ms)?;
    }
    let (verified, _pin) = hub
        .receive(
            scope.id(),
            reader.chunks(),
            (&authority.verifier, &authority.membership),
            head,
        )
        .await?;
    if let Err(error) = scope
        .merge_head(verified.clone(), at, policies, Durability::FullSync)
        .await
    {
        if !matches!(error, DbError::Store(StoreError::EpochFenced(_))) || local.head().is_none() {
            return Err(error.into());
        }
        let candidate = reader.snapshot_at(Some(verified.clone())).await?;
        if reader.lowest_common_ancestor(&local, &candidate).await? != local.commit_cap() {
            return Err(error.into());
        }
        crate::coordination::persist_authoritative_ref(reader.chunks(), verified).await?;
    }
    Ok(())
}

async fn upload_proposal(
    hub: &crate::hub::HubSession,
    scope: &LocalScope,
    authority: &ScopeAuthority,
    proposal: &ScopeSnapshot,
    head: &SignedRefHead,
) -> Result<()> {
    let previous = hub.branch(scope.writer()).await?;
    let expected = previous.as_ref().map(SignedRefHead::hash).transpose()?;
    if expected == Some(head.hash()?) {
        return Ok(());
    }
    let reader = scope.reader();
    let ids = reader
        .reachable_ids(proposal, usize::MAX)
        .await?
        .into_iter()
        .collect::<Vec<_>>();
    let _pin = reader.chunks().pin_batch(&ids).await?;
    let access = HubBlobAccess::new(reader.chunks(), hub);
    for cap in blob_references(scope, proposal).await? {
        upload_retained_blob(&access, &cap, proposal, authority).await?;
    }
    hub.upload(reader.chunks(), &ids).await?;
    hub.publish_branch(expected, head).await
}

async fn upload_retained_blob<S: ChunkStore + Clone>(
    access: &HubBlobAccess<'_, S>,
    cap: &BlobCap,
    local: &ScopeSnapshot,
    authority: &ScopeAuthority,
) -> Result<()> {
    let mismatch = |error: &Error| matches!(error, Error::Db(error) if wrong_epoch(error));
    let latest = match access.upload_blob(cap, local.crypto()).await {
        Err(error) if mismatch(&error) => error,
        outcome => return outcome,
    };
    let current = local.head().map_or(0, |head| head.key_epoch);
    for epoch in (0..current).rev() {
        let Ok(crypto) = authority.crypto(epoch) else {
            continue;
        };
        match access.upload_blob(cap, &crypto).await {
            Err(error) if mismatch(&error) => {}
            outcome => return outcome,
        }
    }
    Err(latest)
}

#[cfg(test)]
mod tests {
    use crate::hub::tests::{TestHub, serve_sync_tcp};
    use octoii_core::agent::{InboxItem, MessagePart, ThreadEvent};
    use octoii_core::schema::{STATE, encode};
    use octoii_core::view::ArtifactEntry;
    use siphon_db::KeyRange;
    use siphon_store::{ChunkStore, Durability};
    use tokio::net::TcpListener;

    use super::*;
    use octoii_client::NewThread;

    #[tokio::test]
    async fn blob_references_include_artifacts_only_reachable_from_a_turn_checkpoint() {
        use octoii_core::agent::turn_checkpoint;
        use siphon_durable::{KvOp, TurnCommit, claim_and_commit_turn};
        use std::num::NonZeroU64;

        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                mode: octoii_core::permissions::Mode::Default,
                title: "retained artifact".into(),
                model: "unconfigured/fixture".into(),
                workspace: None,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let mut base = scope.begin().await.unwrap();
        let blobs = BlobStore::new(scope.reader().chunks(), base.snapshot().crypto());
        let (cap, pin) = blobs
            .write(b"content".as_slice(), Durability::FullSync)
            .await
            .unwrap()
            .into_parts();
        let key = artifact_key("artifact");
        base.retain(pin);
        base.put(
            key.clone(),
            encode(&ArtifactManifest {
                id: "artifact".into(),
                title: "Retained artifact".into(),
                revision: 1,
                files: [(
                    "document".into(),
                    ArtifactEntry {
                        media_type: "text/plain".into(),
                        size: 7,
                        blob: cap.0.clone(),
                    },
                )]
                .into(),
            })
            .unwrap(),
        )
        .unwrap();
        let at = profile.commit_time(base.snapshot()).unwrap();
        scope.commit(base, at, Durability::FullSync).await.unwrap();
        claim_and_commit_turn(
            &scope,
            scope.begin().await.unwrap(),
            profile.timestamp().physical_ms,
            NonZeroU64::new(30_000).unwrap(),
            TurnCommit {
                checkpoint_pin: Some(turn_checkpoint(1).unwrap()),
                kv_ops: vec![KvOp::Delete { key: key.clone() }],
                ..TurnCommit::default()
            },
        )
        .await
        .unwrap();
        let snapshot = scope.reader().snapshot().await.unwrap();
        assert!(scope.reader().get(&snapshot, &key).await.unwrap().is_none());
        assert_eq!(blob_references(&scope, &snapshot).await.unwrap(), [cap]);
    }

    #[tokio::test]
    async fn hub_receives_ciphertext_and_lazily_returns_an_artifact_range() {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(directory.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                mode: octoii_core::permissions::Mode::Default,
                title: "artifact test".into(),
                model: "gpt-4.1-mini".into(),
                workspace: None,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let mut tx = scope.begin().await.unwrap();
        let source = b"private artifact content";
        let store = BlobStore::new(scope.reader().chunks(), tx.snapshot().crypto());
        let staged = store
            .write(source.as_slice(), Durability::FullSync)
            .await
            .unwrap();
        let (cap, guard) = staged.into_parts();
        let blob_ids: Vec<_> = store
            .reachable_ids(&cap)
            .await
            .unwrap()
            .into_iter()
            .collect();
        tx.retain(guard);
        let manifest = ArtifactManifest {
            id: "artifact".into(),
            title: "artifact".into(),
            revision: 1,
            files: [(
                "test.txt".into(),
                ArtifactEntry {
                    media_type: "text/plain".into(),
                    size: source.len() as u64,
                    blob: cap.0,
                },
            )]
            .into(),
        };
        tx.put(artifact_key("artifact"), encode(&manifest).unwrap())
            .unwrap();
        let at = profile.commit_time(tx.snapshot()).unwrap();
        scope.commit(tx, at, Durability::FullSync).await.unwrap();
        let secret = "private-key-only-in-encrypted-vault";
        profile.set_secret("test-key", secret.into()).await.unwrap();

        let hub = TestHub::provision(&profile).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HubClient::tcp(listener.local_addr().unwrap());
        let sync = async {
            profile.sync(&client).await.unwrap();
            let vault = profile.secrets().unwrap();
            let snapshot = vault.reader().snapshot().await.unwrap();
            let ids: Vec<_> = vault
                .reader()
                .reachable_ids(&snapshot, usize::MAX)
                .await
                .unwrap()
                .into_iter()
                .collect();
            for chunk in hub.store(vault.id()).get_batch(&ids).await.unwrap() {
                let chunk = chunk.expect("vault ciphertext reached hub");
                assert!(
                    !chunk
                        .windows(secret.len())
                        .any(|window| window == secret.as_bytes())
                );
            }
            scope
                .reader()
                .chunks()
                .delete_batch(&blob_ids)
                .await
                .unwrap();
            assert!(
                profile
                    .read_artifact_file(&thread.id, "artifact", "test.txt", (8, 8), None)
                    .await
                    .is_err()
            );
            let contents = profile
                .read_artifact_file(&thread.id, "artifact", "test.txt", (8, 8), Some(&client))
                .await
                .unwrap();
            assert_eq!(contents, &source[8..16]);
        };
        tokio::select! {
            _ = Box::pin(sync) => {},
            failure = Box::pin(serve_sync_tcp(listener, &hub)) => panic!("hub stopped: {failure:?}"),
        }
    }

    #[tokio::test]
    async fn hub_admits_an_enrolled_device_and_immediately_rejects_it_after_revocation() {
        let owner_dir = tempfile::tempdir().unwrap();
        let member_dir = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let authority = owner.authority_id();
        let thread = owner
            .create_thread(NewThread {
                mode: octoii_core::permissions::Mode::Default,
                title: "Shared encrypted thread".into(),
                model: "test".into(),
                workspace: None,
            })
            .await
            .unwrap();

        let hub = TestHub::provision(&owner).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HubClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            owner.sync(&client).await.unwrap();

            let request = LocalProfile::device_request(member_dir.path(), "member".into()).unwrap();
            let grant = owner.add_device(&request).await.unwrap();
            owner.sync(&client).await.unwrap();
            let member = LocalProfile::join(member_dir.path(), grant, authority)
                .await
                .unwrap();
            member.sync(&client).await.unwrap();
            assert_eq!(member.thread(&thread.id).await.unwrap().title, thread.title);

            let initial = owner.roster(owner.catalog().id()).unwrap().key_epoch;
            owner.revoke_device(member.device_id()).await.unwrap();
            assert_eq!(
                owner.roster(owner.catalog().id()).unwrap().key_epoch,
                initial + 1
            );
            owner.publish_hub_rosters(&client).await.unwrap();
            assert!(matches!(
                member.sync(&client).await,
                Err(Error::Store(StoreError::Unauthorized))
            ));
            owner.sync(&client).await.unwrap();
        };
        tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(20), Box::pin(exercise)) => result.unwrap(),
            failure = Box::pin(serve_sync_tcp(listener, &hub)) => panic!("hub stopped: {failure:?}"),
        }
    }
    #[tokio::test]
    async fn hub_relays_foreign_leased_offline_inbox_and_three_profiles_converge() {
        use octoii_core::agent::{AgentMachine, UserMessage};
        use octoii_core::llm::{FileRef, InputContent};
        use siphon_durable::{DurableEngine, EffectId, EffectRunner, Step};
        use siphon_store::ScopeId;
        use std::num::NonZeroU64;
        struct NoEffects;
        impl EffectRunner for NoEffects {
            async fn run(
                &self,
                _: ScopeId,
                _: EffectId,
                kind: Bytes,
                _: Bytes,
            ) -> std::result::Result<Bytes, Bytes> {
                assert_eq!(kind.as_ref(), octoii_core::agent::LLM_EFFECT_KIND);
                Ok(encode(&octoii_core::llm::LlmResponse {
                    text: "drained".into(),
                    ..Default::default()
                })
                .unwrap())
            }
        }
        let mac_dir = tempfile::tempdir().unwrap();
        let phone_dir = tempfile::tempdir().unwrap();
        let vps_dir = tempfile::tempdir().unwrap();
        let mac = LocalProfile::init(mac_dir.path()).await.unwrap();
        let thread = mac
            .create_thread(NewThread {
                title: "offline branch".into(),
                model: "unconfigured/model".into(),
                workspace: None,
                mode: octoii_core::permissions::Mode::Default,
            })
            .await
            .unwrap();
        let phone_request =
            LocalProfile::device_request(phone_dir.path(), "iPhone".into()).unwrap();
        let vps_request = LocalProfile::device_request(vps_dir.path(), "VPS".into()).unwrap();
        mac.add_device(&phone_request).await.unwrap();
        let vps_grant = mac.add_device(&vps_request).await.unwrap();
        let phone = LocalProfile::join(
            phone_dir.path(),
            mac.export_device(phone_request.device).unwrap(),
            mac.authority_id(),
        )
        .await
        .unwrap();
        let vps = LocalProfile::join(vps_dir.path(), vps_grant, mac.authority_id())
            .await
            .unwrap();
        let hub = TestHub::provision(&mac).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HubClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            mac.sync(&client).await.unwrap();
            phone.sync(&client).await.unwrap();
            vps.sync(&client).await.unwrap();
            let scope = mac.execution_scope(thread.scope_id, Some(&client)).unwrap();
            let mut engine = DurableEngine::new(
                &scope,
                AgentMachine::new(thread.scope_id, mac.clock(), Default::default()),
                mac.clock(),
                NoEffects,
                NonZeroU64::new(60_000).unwrap(),
            );
            assert_eq!(Box::pin(engine.acquire()).await.unwrap(), 1);
            phone.sync(&client).await.unwrap();
            vps.sync(&client).await.unwrap();
            let phone_scope = phone.scope(thread.scope_id).unwrap();
            let cached = phone_scope.reader().snapshot().await.unwrap();
            assert_eq!(cached.head().unwrap().lease.unwrap().owner, mac.device_id());
            for key in [STATE, b"e/forbidden"] {
                let mut tx = phone_scope.begin_non_fenced().await.unwrap();
                tx.put(key, b"forbidden" as &[u8]).unwrap();
                assert!(
                    phone_scope
                        .commit_non_fenced(
                            tx,
                            phone.commit_time(&cached).unwrap(),
                            &thread_policies(),
                            Durability::FullSync
                        )
                        .await
                        .is_err()
                );
            }
            let attachment = b"private detached attachment";
            let (cap, _pin) = BlobStore::new(phone_scope.reader().chunks(), cached.crypto())
                .write(attachment.as_slice(), Durability::FullSync)
                .await
                .unwrap()
                .into_parts();
            let message = UserMessage {
                parts: vec![
                    MessagePart::Content(InputContent::text("offline message")),
                    MessagePart::Content(InputContent::InputFile {
                        file: FileRef {
                            reference: format!("blob:{}", hex::encode(cap.encode())),
                            filename: Some("offline.pdf".into()),
                            media_type: "application/pdf".into(),
                        },
                    }),
                ],
                active_view: None,
                sender_device: phone.device_id(),
            };
            phone
                .enqueue(&thread.id, &InboxItem::SubmitMessage(message))
                .await
                .unwrap();
            assert_eq!(
                phone_scope.reader().snapshot().await.unwrap().ref_hash(),
                cached.ref_hash()
            );
            assert!(
                phone_scope
                    .reader()
                    .snapshot_non_fenced(phone.device_id())
                    .await
                    .unwrap()
                    .head()
                    .unwrap()
                    .is_detached()
            );
            phone.sync(&client).await.unwrap();
            Box::pin(async {
                let range = (0, attachment.len());
                assert!(
                    vps.read_blob_range(thread.scope_id, &cap, range, None)
                        .await
                        .is_err()
                );
                assert_eq!(
                    vps.read_blob_range(thread.scope_id, &cap, range, Some(&client))
                        .await
                        .unwrap(),
                    attachment.as_slice()
                );
            })
            .await;
            mac.sync(&client).await.unwrap();
            let merged = scope.reader().snapshot().await.unwrap();
            assert_eq!(merged.head().unwrap().lease.unwrap().epoch, 1);
            assert_eq!(merged.head().unwrap().lease.unwrap().owner, mac.device_id());
            assert_eq!(Box::pin(engine.step()).await.unwrap(), Step::Signal);
            phone.sync(&client).await.unwrap();
            vps.sync(&client).await.unwrap();
            let canonical = scope.reader().snapshot().await.unwrap();
            let bytes = scope
                .reader()
                .range(&canonical, KeyRange::default())
                .await
                .unwrap();
            for peer in [&phone, &vps] {
                let replica = peer.scope(thread.scope_id).unwrap();
                let snapshot = replica.reader().snapshot().await.unwrap();
                assert_eq!(snapshot.ref_hash(), canonical.ref_hash());
                assert_eq!(
                    replica
                        .reader()
                        .range(&snapshot, KeyRange::default())
                        .await
                        .unwrap(),
                    bytes
                );
            }
            // A sender can lose its acknowledgement after the recipient has
            // consumed the native signal. Re-delivery must reuse Siphon's receipt.
            let signal = siphon_durable::RoutedSignal {
                id: siphon_durable::SignalId([77; 16]),
                target: thread.scope_id,
                topic: Bytes::from_static(octoii_core::agent::THREAD_SIGNAL_TOPIC),
                payload: encode(&octoii_core::agent::ThreadSignal {
                    sender: thread.scope_id,
                    caller_mode: octoii_core::permissions::Mode::FullAccess,
                    text: "relayed exactly once".into(),
                    handoff: None,
                    artifacts: Vec::new(),
                    action: Default::default(),
                    kind: Default::default(),
                    merge_source: None,
                    settlement_request: None,
                })
                .unwrap(),
            };
            vps.route_signal(signal.clone(), Some(&client))
                .await
                .unwrap();
            mac.sync(&client).await.unwrap();
            for _ in 0..8 {
                if Box::pin(engine.step()).await.unwrap() == Step::Idle {
                    break;
                }
            }
            vps.route_signal(signal, Some(&client)).await.unwrap();
            mac.sync(&client).await.unwrap();
            assert_eq!(Box::pin(engine.step()).await.unwrap(), Step::Idle);
            let events = mac.history(&thread.id).await.unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|(_, event)| matches!(
                        event,
                        ThreadEvent::PeerExchange {
                            direction: octoii_core::agent::PeerExchangeDirection::Received,
                            excerpt,
                            ..
                        } if excerpt == "relayed exactly once"
                    ))
                    .count(),
                1
            );
        };
        tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(20), Box::pin(exercise)) => result.unwrap(),
            result = serve_sync_tcp(listener, &hub) => panic!("hub stopped: {result:?}"),
        }
    }

    #[tokio::test]
    async fn hub_cutoff_rebases_detached_intents_onto_its_latest_verified_parent() {
        use crate::hub::unix_millis;
        use siphon_durable::{
            RoutedSignal, SignalId, TurnCommit, claim_and_commit_turn, post_detached_signal,
        };
        use std::num::NonZeroU64;

        let owner_dir = tempfile::tempdir().unwrap();
        let peer_dir = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let thread = owner
            .create_thread(NewThread {
                title: "Offline Hub intents".into(),
                model: "fixture/unused".into(),
                workspace: None,
                mode: octoii_core::permissions::Mode::Default,
            })
            .await
            .unwrap();
        let request = LocalProfile::device_request(peer_dir.path(), "Peer".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(peer_dir.path(), grant, owner.authority_id())
            .await
            .unwrap();
        let scope_id = thread.scope_id;
        let hub = TestHub::provision(&owner).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HubClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            owner.sync(&client).await.unwrap();
            let owner_scope = owner.execution_scope(scope_id, Some(&client)).unwrap();
            claim_and_commit_turn(
                &owner_scope,
                owner_scope.begin().await.unwrap(),
                owner.timestamp().physical_ms,
                NonZeroU64::new(60_000).unwrap(),
                TurnCommit::default(),
            )
            .await
            .unwrap();
            peer.sync(&client).await.unwrap();
            let peer_scope = peer.scope(scope_id).unwrap();
            let intents = [7, 8].map(|number| RoutedSignal {
                id: SignalId([number; 16]),
                target: scope_id,
                topic: Bytes::from_static(b"fixture"),
                payload: Bytes::from(vec![number]),
            });
            for signal in &intents {
                assert!(matches!(
                    post_detached_signal(&peer_scope, signal, peer.timestamp().physical_ms)
                        .await
                        .unwrap(),
                    DetachedPost::Queued(_)
                ));
            }
            let old = peer_scope
                .reader()
                .snapshot_non_fenced(peer.device_id())
                .await
                .unwrap();
            let old = old.head().unwrap();
            let cutoff_ms = old.hlc.physical_ms;
            let tx = owner_scope.begin().await.unwrap();
            let at = owner.commit_time(tx.snapshot()).unwrap();
            let canonical = owner_scope
                .commit(tx, at, Durability::FullSync)
                .await
                .unwrap();
            assert_eq!(canonical.head.lease.unwrap().owner, owner.device_id());
            while unix_millis().unwrap() <= cutoff_ms {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            hub.restore_gc_cutoff(&owner, scope_id, cutoff_ms)
                .await
                .unwrap();
            let roster = peer.roster(scope_id).unwrap();
            let credential = HubCredential::new(
                peer.sync_signer(),
                Some(roster.id().unwrap()),
                roster.key_epoch,
            );
            let session = client.hub(scope_id, &credential).await.unwrap();
            assert!(
                matches!(session.publish_branch(None, old).await, Err(Error::Hub(HubError::GcPublicationFenced { cutoff_ms: observed })) if observed == cutoff_ms)
            );
            assert!(session.branch(peer.device_id()).await.unwrap().is_none());
            peer.sync(&client).await.unwrap();
            let rebuilt = session.branch(peer.device_id()).await.unwrap().unwrap();
            assert!(rebuilt.hlc.physical_ms > cutoff_ms);
            assert_eq!(rebuilt.parents.as_slice(), &[canonical.hash]);
            assert_eq!(rebuilt.lease, canonical.head.lease);
            assert_eq!(rebuilt.key_epoch, canonical.head.key_epoch);
            let reader = peer_scope.reader();
            let snapshot = reader.snapshot_at(Some(rebuilt.clone())).await.unwrap();
            let recovered = read_detached_inbox(reader, &snapshot).await.unwrap();
            assert_eq!(
                recovered.iter().map(|signal| signal.id).collect::<Vec<_>>(),
                intents.iter().map(|signal| signal.id).collect::<Vec<_>>()
            );
            peer.sync(&client).await.unwrap();
            assert_eq!(
                session.branch(peer.device_id()).await.unwrap(),
                Some(rebuilt)
            );
        };
        tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(10), Box::pin(exercise)) => result.unwrap(),
            result = serve_sync_tcp(listener, &hub) => panic!("hub stopped: {result:?}"),
        }
    }
}
