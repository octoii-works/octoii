use bytes::Bytes;
use octoii_core::agent::{MessagePart, ThreadEvent, read_timeline};
use octoii_core::catalog::catalog_policies;
use octoii_core::memory::{memory_policies, memory_scope_id};
use octoii_core::schema::{artifact_key, decode, thread_policies};
use octoii_core::view::{ArtifactManifest, ViewEvidence};
use octoii_edge::{EdgeError, EdgeSyncClient, HubCredential};
use siphon_db::{BlobCap, BlobStore, DbError, KeyRange, MergePolicies, ScopeSnapshot};
use siphon_store::StoreError;

use crate::{Error, LocalProfile, LocalScope, Result};

pub fn sync_client(endpoint: &str) -> Result<EdgeSyncClient> {
    if let Some(address) = endpoint.strip_prefix("tcp://") {
        return address
            .parse()
            .map(EdgeSyncClient::tcp)
            .map_err(|_| Error::InvalidSyncEndpoint);
    }
    let url = reqwest::Url::parse(endpoint).map_err(|_| Error::InvalidSyncEndpoint)?;
    match url.scheme() {
        "http" | "https" => Ok(EdgeSyncClient::http(url)),
        "ws" | "wss" => Ok(EdgeSyncClient::websocket(url)),
        _ => Err(Error::InvalidSyncEndpoint),
    }
}

impl LocalProfile {
    pub async fn sync(&self, client: &EdgeSyncClient) -> Result<()> {
        self.sync_scope(client, self.catalog(), &catalog_policies())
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
            match store.read_range(&file.blob, offset, limit).await {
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
                    match access
                        .read_blob_range(&file.blob, &crypto, offset, limit)
                        .await
                    {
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
    for (_, event) in timeline {
        if let ThreadEvent::UserMessage { parts, .. } = event {
            blobs.extend(parts.into_iter().filter_map(|part| {
                match part {
                    MessagePart::ViewRef(reference) => match reference.evidence {
                        ViewEvidence::Snapshot { blob, .. } => Some(blob),
                        ViewEvidence::Text { .. } => None,
                    },
                    MessagePart::Content(
                        octoii_core::llm::InputContent::InputImage { file, .. }
                        | octoii_core::llm::InputContent::InputFile { file },
                    ) => file
                        .reference
                        .strip_prefix("blob:")
                        .and_then(|text| hex::decode(text).ok())
                        .and_then(|bytes| BlobCap::decode(&bytes).ok()),
                    MessagePart::Content(_) | MessagePart::Text(_) => None,
                }
            }));
        }
    }
    Ok(blobs)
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
    use crate::NewThread;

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
        let mut owner = LocalProfile::init(owner_dir.path()).await.unwrap();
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
}
