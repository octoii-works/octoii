use bytes::Bytes;
use octoii_core::agent::{
    AgentState, InboxItem, MessagePart, QueuedMessageAction, ScriptCheckpoint, ThreadEvent,
    read_timeline,
};
use octoii_core::catalog::catalog_policies;
use octoii_core::memory::{memory_policies, memory_scope_id};
use octoii_core::schema::{INBOX, STATE, artifact_key, decode, thread_policies};
use octoii_core::view::{ArtifactManifest, ViewEvidence};
use octoii_edge::{EdgeError, EdgeSyncClient, HubCredential};
use siphon_db::{BlobCap, BlobStore, DbError, KeyRange, MergePolicies, ScopeSnapshot};
use siphon_store::StoreError;

use crate::{Error, ExecutionScope, LocalProfile, LocalScope, Result};

pub fn sync_client(endpoint: &str) -> Result<EdgeSyncClient> {
    use octoii_client::SyncEndpoint;

    match endpoint.parse().map_err(|_| Error::InvalidSyncEndpoint)? {
        SyncEndpoint::Tcp(address) => Ok(EdgeSyncClient::tcp(address)),
        SyncEndpoint::Http(url) => Ok(EdgeSyncClient::http(url)),
        SyncEndpoint::WebSocket(url) => Ok(EdgeSyncClient::websocket(url)),
    }
}

impl LocalProfile {
    pub async fn sync(&self, client: &EdgeSyncClient) -> Result<()> {
        self.refresh_tunnel_roster()?;
        self.sync_scope(client, &self.catalog(), &catalog_policies())
            .await?;
        let memory = self.scope(memory_scope_id(self.authority_id()))?;
        self.sync_scope(client, &memory, &memory_policies()).await?;
        for roster in self.current_rosters()? {
            if [self.catalog().id(), memory.id()].contains(&roster.scope_id) {
                continue;
            }
            let scope = self.scope(roster.scope_id)?;
            self.sync_scope(client, &scope, &thread_policies()).await?;
        }
        Ok(())
    }

    pub(crate) async fn route_signal(
        &self,
        signal: siphon_durable::RoutedSignal,
        hub: Option<&EdgeSyncClient>,
    ) -> Result<()> {
        let target = signal.target;
        self.thread(&hex::encode(target.0)).await?;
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
                    .publish_proposal(
                        &local,
                        &credential,
                        &authority.membership,
                        async |snapshot| blob_references(&local, snapshot).await,
                    )
                    .await?;
            }
            None => {
                octoii_core::agent::submit_inbox(&local, self.timestamp(), &item).await?;
            }
        }
        Ok(())
    }

    async fn sync_scope(
        &self,
        client: &EdgeSyncClient,
        scope: &LocalScope,
        policies: &MergePolicies,
    ) -> Result<()> {
        let authority = self.scope_authority(scope.id())?;
        let roster = &authority.roster;
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        let snapshot = scope.reader().snapshot().await?;
        client
            .sync_scope_with_blobs(
                scope,
                &credential,
                (&authority.verifier, &authority.membership),
                self.commit_time(&snapshot)?,
                policies,
                async |snapshot| blob_references(scope, snapshot).await,
            )
            .await?;
        client
            .publish_proposal(
                scope,
                &credential,
                &authority.membership,
                async |snapshot| blob_references(scope, snapshot).await,
            )
            .await?;
        let snapshot = scope.reader().snapshot().await?;
        if !client.is_tunnel()
            && snapshot.head().and_then(|h| h.lease).is_some_and(|lease| {
                lease.owner == self.device_id() && self.timestamp() < lease.expires_at
            })
        {
            let coordinated = self.execution_scope(scope.id(), Some(client))?;
            self.merge_thread_proposals(&coordinated, client).await?;
        }
        Ok(())
    }

    pub(crate) async fn has_unmerged_proposals(
        &self,
        scope: &LocalScope,
        client: &EdgeSyncClient,
    ) -> Result<bool> {
        let authority = self.scope_authority(scope.id())?;
        let roster = &authority.roster;
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        let writers = roster.devices.keys().copied().collect::<Vec<_>>();
        Ok(client
            .has_unmerged_proposals(
                scope,
                &credential,
                (&authority.verifier, &authority.membership),
                &writers,
            )
            .await?)
    }

    pub(crate) async fn merge_thread_proposals(
        &self,
        scope: &ExecutionScope,
        client: &EdgeSyncClient,
    ) -> Result<()> {
        let authority = self.scope_authority(scope.id())?;
        let roster = &authority.roster;
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        let writers = roster.devices.keys().copied().collect::<Vec<_>>();
        let snapshot = scope.reader().snapshot().await?;
        client
            .merge_proposals(
                scope,
                &credential,
                (&authority.verifier, &authority.membership),
                &writers,
                self.commit_time(&snapshot)?,
                &thread_policies(),
            )
            .await?;
        Ok(())
    }

    pub async fn read_artifact_file(
        &self,
        thread: &str,
        artifact: &str,
        path: &str,
        range: (u64, usize),
        hub: Option<&EdgeSyncClient>,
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
        self.read_blob_range(scope.id(), &file.blob, range, hub)
            .await
    }

    pub async fn read_blob_range(
        &self,
        scope_id: siphon_store::ScopeId,
        cap: &BlobCap,
        range: (u64, usize),
        hub: Option<&EdgeSyncClient>,
    ) -> Result<Bytes> {
        let scope = self.scope(scope_id)?;
        let (offset, limit) = range;
        let authority = self.scope_authority(scope.id())?;
        let roster = &authority.roster;
        let epochs = (0..=roster.key_epoch).rev();
        let mut previous_error = DbError::Store(StoreError::DecryptionFailed);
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
                    let access = hub
                        .blob_access(scope.id(), &credential, scope.reader().chunks())
                        .await?;
                    match access.read_blob_range(cap, &crypto, offset, limit).await {
                        Ok(bytes) => return Ok(bytes),
                        Err(EdgeError::Database(error)) if wrong_epoch(&error) => {
                            previous_error = error
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                Err(error) if wrong_epoch(&error) => previous_error = error,
                Err(error) => return Err(error.into()),
            }
        }
        Err(previous_error.into())
    }
}

fn wrong_epoch(error: &DbError) -> bool {
    matches!(
        error,
        DbError::Store(StoreError::DecryptionFailed | StoreError::IntegrityMismatch)
    )
}

async fn blob_references(
    scope: &LocalScope,
    snapshot: &ScopeSnapshot,
) -> octoii_edge::Result<Vec<BlobCap>> {
    let mut blobs = Vec::new();
    for value in scope
        .reader()
        .range(snapshot, KeyRange::prefix(b"script/"))
        .await?
        .into_values()
    {
        let checkpoint: ScriptCheckpoint =
            decode(&value).map_err(|_| EdgeError::Protocol("invalid script checkpoint"))?;
        blobs.extend([checkpoint.source, checkpoint.catalog]);
    }
    for raw in scope
        .reader()
        .range(snapshot, KeyRange::prefix(b"a/"))
        .await?
        .into_values()
    {
        let manifest: ArtifactManifest =
            decode(&raw).map_err(|_| EdgeError::Protocol("invalid artifact manifest"))?;
        blobs.extend(manifest.files.into_values().map(|file| file.blob));
    }
    let timeline =
        read_timeline((scope).reader(), snapshot)
            .await
            .map_err(|error| match error {
                octoii_core::agent::AgentError::Db(error) => EdgeError::Database(error),
                _ => EdgeError::Protocol("invalid thread timeline"),
            })?;
    let mut parts = Vec::new();
    for (_, event) in timeline {
        if let ThreadEvent::UserMessage { parts: message, .. } = event {
            parts.extend(message);
        }
    }
    if let Some(raw) = scope.reader().get(snapshot, STATE).await? {
        let state: AgentState =
            decode(raw.as_ref()).map_err(|_| EdgeError::Protocol("invalid agent state"))?;
        parts.extend(
            state
                .pending_messages()
                .flat_map(|message| message.parts.iter().cloned()),
        );
    }
    for bytes in scope
        .reader()
        .range(snapshot, KeyRange::prefix(INBOX))
        .await?
        .into_values()
    {
        let item = decode(&bytes).map_err(|_| EdgeError::Protocol("invalid inbox item"))?;
        match item {
            InboxItem::SubmitMessage(message) | InboxItem::Steer(message) => {
                parts.extend(message.parts)
            }
            InboxItem::QueuedMessage(QueuedMessageAction::Add(entry)) => {
                parts.extend(entry.message.parts)
            }
            _ => {}
        }
    }
    for part in parts {
        if let Some(cap) = part_blob(part)? {
            blobs.push(cap);
        }
    }
    Ok(blobs)
}

fn part_blob(part: MessagePart) -> octoii_edge::Result<Option<BlobCap>> {
    match part {
        MessagePart::ViewRef(reference) => Ok(match reference.evidence {
            ViewEvidence::Snapshot { blob, .. } => Some(blob),
            ViewEvidence::Text { .. } => None,
        }),
        MessagePart::Content(
            octoii_core::llm::InputContent::InputImage { file, .. }
            | octoii_core::llm::InputContent::InputFile { file },
        ) => {
            let reference = file
                .reference
                .strip_prefix("blob:")
                .ok_or(EdgeError::Protocol(
                    "file needs an encrypted blob capability",
                ))?;
            let encoded = hex::decode(reference)
                .map_err(|_| EdgeError::Protocol("invalid blob capability"))?;
            Ok(Some(BlobCap::decode(&encoded)?))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use octoii_core::schema::encode;
    use octoii_core::view::ArtifactEntry;
    use octoii_edge::{SyncHubHandler, serve_sync_tcp};
    use siphon_store::{ChunkStore, Durability, MemStore, PersonalVerifier};
    use tokio::net::TcpListener;

    use super::*;
    use octoii_client::NewThread;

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
            files: [(
                "test.txt".into(),
                ArtifactEntry {
                    media_type: "text/plain".into(),
                    size: source.len() as u64,
                    blob: cap,
                },
            )]
            .into(),
        };
        tx.put(artifact_key("artifact"), encode(&manifest).unwrap());
        let at = profile.commit_time(tx.snapshot()).unwrap();
        scope.commit(tx, at, Durability::FullSync).await.unwrap();
        let secret = "private-key-only-in-encrypted-vault";
        profile.set_secret("test-key", secret.into()).await.unwrap();

        let store = Arc::new(MemStore::new());
        let authority = ed25519_dalek::VerifyingKey::from_bytes(&profile.authority_id().0).unwrap();
        let mut verifier = PersonalVerifier::new(authority);
        for id in [
            profile.catalog().id(),
            memory_scope_id(profile.authority_id()),
            scope.id(),
        ] {
            verifier
                .install_roster(profile.roster(id).unwrap())
                .unwrap();
        }
        let hub = SyncHubHandler::new(Arc::clone(&store), verifier);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = EdgeSyncClient::tcp(listener.local_addr().unwrap());
        let sync = async {
            profile.sync(&client).await.unwrap();
            let catalog = profile.catalog();
            let snapshot = catalog.reader().snapshot().await.unwrap();
            let ids: Vec<_> = catalog
                .reader()
                .reachable_ids(&snapshot, usize::MAX)
                .await
                .unwrap()
                .into_iter()
                .collect();
            for chunk in store.get_batch(&ids).await.unwrap() {
                let chunk = chunk.expect("catalog ciphertext reached hub");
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
        use octoii_edge::HubRosterVerifier;

        let owner_dir = tempfile::tempdir().unwrap();
        let member_dir = tempfile::tempdir().unwrap();
        let hub_dir = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let authority = owner.authority_id();
        let authority_key = ed25519_dalek::VerifyingKey::from_bytes(&authority.0).unwrap();
        let thread = owner
            .create_thread(NewThread {
                mode: octoii_core::permissions::Mode::Default,
                title: "Shared encrypted thread".into(),
                model: "test".into(),
                workspace: None,
            })
            .await
            .unwrap();

        let auth = HubRosterVerifier::open(hub_dir.path(), authority_key, []).unwrap();
        let hub = SyncHubHandler::with_rosters(MemStore::new(), auth);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = EdgeSyncClient::tcp(listener.local_addr().unwrap());
        let announce = async |profile: &LocalProfile| {
            for roster in profile.current_rosters().unwrap() {
                client.publish_roster(&roster).await.unwrap();
            }
        };
        let exercise = async {
            announce(&owner).await;
            owner.sync(&client).await.unwrap();

            let request = LocalProfile::device_request(member_dir.path(), "member".into()).unwrap();
            let grant = owner.add_device(&request).await.unwrap();
            announce(&owner).await;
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
            announce(&owner).await;
            assert!(matches!(
                member.sync(&client).await,
                Err(Error::Sync(EdgeError::Unauthorized))
            ));
            owner.sync(&client).await.unwrap();
        };
        tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(20), Box::pin(exercise)) => result.unwrap(),
            failure = Box::pin(serve_sync_tcp(listener, &hub)) => panic!("hub stopped: {failure:?}"),
        }
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn hub_relays_foreign_leased_offline_inbox_and_three_profiles_converge() {
        use crate::{RuntimeConfig, node::tests::TestHost};
        use octoii_core::agent::{AgentMachine, UserMessage, drain_inbox};
        use octoii_core::llm::{FileRef, InputContent};
        use octoii_core::permissions::Sandbox;
        use octoii_core::schema::{INBOX, STATE, thread_policies};
        use octoii_edge::HubRosterVerifier;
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
        let hub_dir = tempfile::tempdir().unwrap();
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
        let authority = ed25519_dalek::VerifyingKey::from_bytes(&mac.authority_id().0).unwrap();
        let hub = SyncHubHandler::with_rosters(
            MemStore::new(),
            HubRosterVerifier::open(hub_dir.path(), authority, []).unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = EdgeSyncClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            for roster in mac.current_rosters().unwrap() {
                client.publish_roster(&roster).await.unwrap();
            }
            mac.sync(&client).await.unwrap();
            phone.sync(&client).await.unwrap();
            vps.sync(&client).await.unwrap();
            let scope = mac.execution_scope(thread.scope_id, Some(&client)).unwrap();
            let mut engine = DurableEngine::new(
                &scope,
                AgentMachine::default(),
                mac.clock(),
                NoEffects,
                NonZeroU64::new(60_000).unwrap(),
            );
            assert_eq!(engine.acquire().await.unwrap(), Some(1));
            phone.sync(&client).await.unwrap();
            vps.sync(&client).await.unwrap();
            let phone_scope = phone.scope(thread.scope_id).unwrap();
            let cached = phone_scope.reader().snapshot().await.unwrap();
            assert_eq!(cached.head().unwrap().lease.unwrap().owner, mac.device_id());
            for key in [STATE, b"e/forbidden"] {
                let mut tx = phone_scope.begin_non_fenced().await.unwrap();
                tx.put(key, b"forbidden" as &[u8]);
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
            let attached = BlobStore::new(phone_scope.reader().chunks(), cached.crypto())
                .write(b"offline attachment".as_slice(), Durability::FullSync)
                .await
                .unwrap();
            let cap = attached.cap().clone();
            let message = UserMessage {
                parts: vec![
                    MessagePart::Content(InputContent::text("offline message")),
                    MessagePart::Content(InputContent::InputFile {
                        file: FileRef {
                            reference: format!("blob:{}", hex::encode(cap.encode())),
                            media_type: "text/plain".into(),
                            filename: Some("offline.txt".into()),
                        },
                    }),
                ],
                active_view: None,
                sender_device: phone.device_id(),
            };
            drop(attached);
            drop(phone_scope);
            drop(phone);
            let start = || {
                let mut config = RuntimeConfig::new(phone_dir.path().into());
                config.hub = Some(EdgeSyncClient::tcp("127.0.0.1:0".parse().unwrap()));
                crate::start(config, || {
                    Box::new(TestHost {
                        sandbox: Sandbox::Confined,
                    })
                })
            };
            let runtime = start().await.unwrap();
            runtime
                .queue(&thread.id, InboxItem::SubmitMessage(message.clone()))
                .await
                .unwrap();
            let queued_id = runtime
                .queue_message(&thread.id, message.clone())
                .await
                .unwrap();
            assert_eq!(
                runtime.reactive().snapshot().threads[&thread.id].queued_messages[0].id,
                queued_id
            );
            runtime
                .cancel_queued_message(&thread.id, queued_id)
                .await
                .unwrap();
            let first_projection = runtime.reactive().snapshot();
            assert!(
                first_projection.threads[&thread.id]
                    .queued_messages
                    .is_empty()
            );
            let pending = &first_projection.threads[&thread.id].pending_inbox_messages;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].message, message);
            runtime.shutdown().await.unwrap();
            let runtime = start().await.unwrap();
            runtime.open_thread(&thread.id).await.unwrap();
            assert_eq!(
                &runtime.reactive().snapshot().threads[&thread.id].pending_inbox_messages,
                pending
            );
            runtime.shutdown().await.unwrap();

            let phone = LocalProfile::open(phone_dir.path()).await.unwrap();
            let phone_scope = phone.scope(thread.scope_id).unwrap();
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
            mac.sync(&client).await.unwrap();
            let merged = scope.reader().snapshot().await.unwrap();
            assert_eq!(merged.head().unwrap().lease.unwrap().epoch, 1);
            assert_eq!(merged.head().unwrap().lease.unwrap().owner, mac.device_id());
            assert_eq!(
                scope
                    .reader()
                    .range(&merged, KeyRange::prefix(INBOX))
                    .await
                    .unwrap()
                    .len(),
                3
            );
            assert_eq!(
                drain_inbox(&scope, &mut engine, &mac.clock())
                    .await
                    .unwrap(),
                3
            );
            assert_eq!(engine.step().await.unwrap(), Step::Signal);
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
                payload: encode(&serde_json::json!({"sender":"vps","text":"relayed exactly once"}))
                    .unwrap(),
            };
            vps.route_signal(signal.clone(), Some(&client))
                .await
                .unwrap();
            mac.sync(&client).await.unwrap();
            assert_eq!(
                octoii_core::agent::forward_inbox(&scope, &mac.clock())
                    .await
                    .unwrap(),
                1
            );
            for _ in 0..8 {
                if engine.step().await.unwrap() == Step::Idle {
                    break;
                }
            }
            vps.route_signal(signal, Some(&client)).await.unwrap();
            mac.sync(&client).await.unwrap();
            assert_eq!(
                octoii_core::agent::forward_inbox(&scope, &mac.clock())
                    .await
                    .unwrap(),
                0
            );
            assert_eq!(engine.step().await.unwrap(), Step::Idle);
            let events = mac.history(&thread.id).await.unwrap();
            assert_eq!(events.iter().filter(|(_,event)|matches!(event,ThreadEvent::ThreadSignal(payload) if payload["text"]=="relayed exactly once")).count(),1);
            let roster = mac.roster(scope.id()).unwrap();
            let credential = HubCredential::new(
                mac.sync_signer(),
                Some(roster.id().unwrap()),
                roster.key_epoch,
            );
            let access = client
                .blob_access(scope.id(), &credential, scope.reader().chunks())
                .await
                .unwrap();
            assert_eq!(
                access
                    .read_blob_range(&cap, canonical.crypto(), 0, 18)
                    .await
                    .unwrap(),
                b"offline attachment".as_slice()
            );
        };
        tokio::select! {result=tokio::time::timeout(std::time::Duration::from_secs(20),exercise)=>result.unwrap(),result=serve_sync_tcp(listener,&hub)=>panic!("hub stopped: {result:?}")}
    }
}
