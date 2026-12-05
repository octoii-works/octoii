mod checkpoint;
mod gc;
mod transport;

use std::collections::BTreeMap;
use std::io;
use std::num::{NonZeroU8, NonZeroU64};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use octoii_runtime::HostClock;
use octoii_runtime::hub::{
    AUDIENCE_REQUEST, HubReply, HubRequest, HubRequestOperation, new_audience,
};
use siphon_hub::{
    BlindGcOutcome, HubResponse, PreparedReachability, PublicRelayCx, ReachabilityDigest,
    SyncHubHandler,
};
use siphon_store::{
    DeviceRoster, GcEpoch, GroupCommitConfig, PackStore, PackStoreConfig, PersonalVerifier,
    ScopeId, StoreError,
};

use self::checkpoint::RosterCheckpoint;
use self::gc::GcCheckpoint;
use super::Result;

pub(super) use self::transport::{serve_http, serve_tcp};

const MAX_SKEW_MS: u64 = 60_000;
const REPLAY_CAPACITY: usize = 16_384;

struct ScopeHub {
    handler: SyncHubHandler<PackStore, PersonalVerifier>,
    checkpoint: RosterCheckpoint,
    gc_checkpoint: GcCheckpoint,
    pending_gc: Option<PreparedReachability<GcEpoch>>,
}

impl ScopeHub {
    async fn handle(
        &mut self,
        incoming: &HubRequest,
        now_ms: u64,
    ) -> siphon_hub::Result<HubResponse> {
        let request = &incoming.request;
        match incoming.operation() {
            HubRequestOperation::Relay(operation) => {
                self.handler
                    .handle(request, operation, now_ms, &self.checkpoint)
                    .await
            }
            HubRequestOperation::Reachability(bytes) => {
                self.pending_gc = Some(
                    self.handler
                        .prepare_reachability(request, ReachabilityDigest::decode(bytes)?, now_ms)
                        .await?,
                );
                Ok(HubResponse::Stored)
            }
        }
    }

    async fn sweep(&mut self, now_ms: u64) -> siphon_hub::Result<()> {
        let Some(mut pending) = self.pending_gc.take() else {
            return Ok(());
        };
        match self
            .handler
            .sweep_reachability(&mut pending, now_ms, &self.gc_checkpoint)
            .await?
        {
            BlindGcOutcome::Waiting { .. } => self.pending_gc = Some(pending),
            BlindGcOutcome::Stale => {}
            BlindGcOutcome::Compacted { reclaimed_bytes } => {
                tracing::debug!(scope = %hex::encode(self.handler.scope().0), reclaimed_bytes, "collected Hub storage");
            }
        }
        Ok(())
    }
}

pub(super) struct NativeHub {
    audience: [u8; 32],
    clock: HostClock,
    scopes: BTreeMap<ScopeId, ScopeHub>,
}

impl NativeHub {
    pub(super) async fn open(
        root: &Path,
        authority: VerifyingKey,
        rosters: &[PathBuf],
        gc_grace_ms: Option<NonZeroU64>,
    ) -> Result<Self> {
        let checkpoints = root.join("rosters");
        std::fs::create_dir_all(&checkpoints)?;
        let mut bootstrap = read_bootstrap(rosters, &authority)?;
        let mut scopes = RosterCheckpoint::scopes(&checkpoints)?;
        scopes.extend(bootstrap.keys().copied());

        // Each startup has its own replay domain. One writer per pack
        // prevents two hosts from serving different domains for a scope.
        let audience = new_audience();
        let mut hubs = BTreeMap::new();
        for scope in scopes {
            let store = PackStore::open_with_config(
                root.join("scopes").join(hex::encode(scope.0)),
                PackStoreConfig {
                    segment_target_bytes: 256 * 1024 * 1024,
                    group_commit: GroupCommitConfig {
                        max_jobs: NonZeroU8::new(16).unwrap(),
                        max_admission_turns: 8,
                    },
                    ..PackStoreConfig::default()
                },
            )?;
            let checkpoint = RosterCheckpoint::new(&checkpoints, scope);
            let (verifier, anchor_revision) = checkpoint
                .open(&store, authority, bootstrap.remove(&scope))
                .await?;
            let gc_checkpoint = GcCheckpoint::new(&checkpoints, scope);
            let mut context = PublicRelayCx::new(scope, audience, MAX_SKEW_MS, REPLAY_CAPACITY);
            if let Some(config) = gc_checkpoint.config(gc_grace_ms, anchor_revision)? {
                context = context.with_reachability_gc(config)?;
            }
            hubs.insert(
                scope,
                ScopeHub {
                    handler: SyncHubHandler::new(context, store, verifier),
                    checkpoint,
                    gc_checkpoint,
                    pending_gc: None,
                },
            );
        }
        Ok(Self {
            audience,
            clock: HostClock::new(),
            scopes: hubs,
        })
    }

    async fn handle(&mut self, message: Bytes) -> siphon_store::Result<Bytes> {
        if message == AUDIENCE_REQUEST {
            return Ok(Bytes::copy_from_slice(&self.audience));
        }
        let incoming = HubRequest::decode(&message)?;
        let request = &incoming.request;
        let response = match self.scopes.get_mut(&request.scope_id) {
            Some(scope) => scope.handle(&incoming, self.clock.now_ms()).await,
            None => Err(StoreError::Unauthorized.into()),
        };
        HubReply::encode(request.nonce, response)
    }

    async fn sweep(&mut self) {
        for (scope, hub) in &mut self.scopes {
            if let Err(error) = hub.sweep(self.clock.now_ms()).await {
                eprintln!(
                    "Hub collection deferred for scope {} ({error})",
                    hex::encode(scope.0)
                );
            }
        }
    }
}

fn read_bootstrap(
    paths: &[PathBuf],
    authority: &VerifyingKey,
) -> Result<BTreeMap<ScopeId, DeviceRoster>> {
    let mut rosters = BTreeMap::new();
    for path in paths {
        let roster = DeviceRoster::decode(&std::fs::read(path)?)?;
        roster.verify_signature(authority)?;
        if rosters.insert(roster.scope_id, roster).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("duplicate bootstrap scope in {}", path.display()),
            )
            .into());
        }
    }
    Ok(rosters)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use octoii_runtime::{
        LocalProfile,
        hub::{HubClient, HubGcProposal},
    };
    use siphon_hub::{HubError, HubOperation, ReachabilityView};
    use siphon_store::{
        ChunkKind, ChunkStore, Durability, PackStoreConfig, RequestContext, SignedRequest,
    };
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn syncs_encrypted_profile_over_native_tcp_http_and_websocket() {
        let root = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(&root.path().join("owner"))
            .await
            .unwrap();
        let peer_path = root.path().join("peer");
        let request = LocalProfile::device_request(&peer_path, "Peer".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(&peer_path, grant, owner.authority_id())
            .await
            .unwrap();

        let mut rosters = Vec::new();
        for roster in owner.current_rosters().unwrap() {
            let path = root.path().join(hex::encode(roster.scope_id.0));
            std::fs::write(&path, roster.encode().unwrap()).unwrap();
            rosters.push(path);
        }
        let disk = root.path().join("hub");
        let authority = VerifyingKey::from_bytes(&owner.authority_id().0).unwrap();
        let hub = NativeHub::open(&disk, authority, &rosters, None)
            .await
            .unwrap();
        let first_audience = hub.audience;
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_client = HubClient::tcp(tcp.local_addr().unwrap());
        let publish = async {
            owner
                .set_secret("live", "kept local and encrypted".into())
                .await
                .unwrap();
            owner.sync(&tcp_client).await.unwrap();
        };
        tokio::select! {
            () = publish => {}
            stopped = serve_tcp(tcp, hub) => panic!("TCP service stopped: {stopped:?}"),
            () = tokio::time::sleep(Duration::from_secs(15)) => panic!("TCP sync timed out"),
        }

        let hub = reopen(&disk, authority, None).await;
        assert_ne!(first_audience, hub.audience);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let http = HubClient::http(format!("http://{endpoint}").parse().unwrap());
        let ws = HubClient::websocket(format!("ws://{endpoint}").parse().unwrap());
        let exercise = async {
            peer.sync(&http).await.unwrap();
            assert_eq!(peer.secret_names().await.unwrap(), ["live"]);
            peer.set_secret("peer", "written over WebSocket".into())
                .await
                .unwrap();
            peer.sync(&ws).await.unwrap();
            owner.sync(&http).await.unwrap();
            assert_eq!(owner.secret_names().await.unwrap(), ["live", "peer"]);
        };
        tokio::select! {
            () = exercise => {}
            stopped = serve_http(listener, hub) => panic!("HTTP service stopped: {stopped:?}"),
            () = tokio::time::sleep(Duration::from_secs(15)) => panic!("HTTP sync timed out"),
        }
    }

    #[tokio::test]
    async fn signed_product_mark_sweeps_ciphertext_and_restores_the_publication_fence() {
        let root = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(&root.path().join("owner"))
            .await
            .unwrap();
        let mut rosters = Vec::new();
        for roster in owner.current_rosters().unwrap() {
            assert_eq!(roster.revision, 0);
            let path = root.path().join(hex::encode(roster.scope_id.0));
            std::fs::write(&path, roster.encode().unwrap()).unwrap();
            rosters.push(path);
        }
        let id = owner.catalog().id();
        let disk = root.path().join("hub");
        let pack = disk.join("scopes").join(hex::encode(id.0));
        let snapshot = owner.catalog().reader().snapshot().await.unwrap();
        let orphans: Vec<_> = (0..8)
            .map(|index| {
                let (cap, wire) = snapshot.crypto().seal(ChunkKind(1), &[index]).unwrap();
                (cap.id, wire)
            })
            .collect();
        let orphan_ids: Vec<_> = orphans.iter().map(|(id, _)| *id).collect();
        {
            let seed = PackStore::open_with_config(
                &pack,
                PackStoreConfig {
                    segment_target_bytes: 1,
                    ..Default::default()
                },
            )
            .unwrap();
            for orphan in &orphans {
                seed.put_batch(std::slice::from_ref(orphan), Durability::FullSync)
                    .await
                    .unwrap();
            }
        }

        let authority = VerifyingKey::from_bytes(&owner.authority_id().0).unwrap();
        let grace = NonZeroU64::new(MAX_SKEW_MS + 1);
        let hub = NativeHub::open(&disk, authority, &rosters, grace)
            .await
            .unwrap();
        let peer_request =
            LocalProfile::device_request(&root.path().join("peer"), "Peer".into()).unwrap();
        owner.add_device(&peer_request).await.unwrap();
        let catalog = owner.catalog();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = HubClient::tcp(tcp.local_addr().unwrap());
        let checkpoint = GcCheckpoint::new(&disk.join("rosters"), id);
        let exercise = async {
            owner.sync(&client).await.unwrap();
            let old = catalog.reader().snapshot().await.unwrap();
            let tx = catalog.begin().await.unwrap();
            let at = owner.commit_time(tx.snapshot()).unwrap();
            let head = catalog
                .commit(tx, at, Durability::FullSync)
                .await
                .unwrap()
                .head;
            assert_eq!(
                owner.propose_hub_gc(&client, id).await.unwrap(),
                HubGcProposal::Accepted
            );
            assert!(
                checkpoint
                    .config(grace, 0)
                    .unwrap()
                    .unwrap()
                    .publication_cutoff_ms
                    .is_none()
            );
            assert!(
                PackStore::open_read_only(&pack)
                    .unwrap()
                    .has_batch(&orphan_ids)
                    .await
                    .unwrap()
                    .into_iter()
                    .all(|present| present)
            );

            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(grace.unwrap().get() + 1_000)).await;
            tokio::time::resume();
            let cutoff = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(cutoff) = checkpoint
                        .config(grace, 0)
                        .unwrap()
                        .unwrap()
                        .publication_cutoff_ms
                    {
                        let reader = PackStore::open_read_only(&pack).unwrap();
                        let live = old.commit_cap().unwrap().id;
                        let reclaimed = reader
                            .has_batch(&orphan_ids)
                            .await
                            .unwrap()
                            .into_iter()
                            .any(|present| !present);
                        if reclaimed && reader.has_batch(&[live]).await.unwrap() == [true] {
                            break cutoff;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            (old.ref_hash(), head, cutoff)
        };
        let (expected, next, cutoff) = tokio::select! {
            done = exercise => done,
            stopped = serve_tcp(tcp, hub) => panic!("TCP service stopped: {stopped:?}"),
        };
        let mut reopened = reopen(&disk, authority, grace).await;
        let now = cutoff + 1;
        let signer = owner.sync_signer();
        let sign = |context: RequestContext, nonce| {
            let mut request = SignedRequest {
                version: SignedRequest::VERSION,
                scope_id: id,
                key_epoch: next.key_epoch,
                auth_ref: next.auth_ref,
                action: context.action,
                timestamp_ms: now,
                nonce: [nonce; 16],
                payload_digest: context.payload_digest,
                writer: next.writer,
                signature: [0; 64],
            };
            request.sign(&signer).unwrap();
            request
        };
        let unknown_view = ReachabilityView::from_heads(id, std::slice::from_ref(&next)).unwrap();
        let wrong_digest = ReachabilityDigest::build_16(unknown_view, []).unwrap();
        let handler = &mut reopened.scopes.get_mut(&id).unwrap().handler;
        let stale = sign(wrong_digest.request_context(&reopened.audience), 5);
        assert!(matches!(
            handler
                .prepare_reachability(&stale, wrong_digest, now)
                .await,
            Err(HubError::StaleReachability)
        ));

        let context = HubOperation::Cas {
            expected,
            next: &next,
            durability: Durability::FullSync,
        }
        .request_context(id, &reopened.audience)
        .unwrap();
        let request = sign(context, 6);
        let result = handler
            .cas(&request, expected, next, Durability::FullSync, now)
            .await;
        assert!(matches!(result, Err(HubError::GcPublicationFenced { .. })));
    }

    async fn reopen(disk: &Path, authority: VerifyingKey, grace: Option<NonZeroU64>) -> NativeHub {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match NativeHub::open(disk, authority, &[], grace).await {
                    Ok(hub) => return hub,
                    Err(error)
                        if matches!(
                            error.downcast_ref::<StoreError>(),
                            Some(StoreError::WriterAlreadyOpen)
                        ) =>
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("reopening Hub: {error}"),
                }
            }
        })
        .await
        .unwrap()
    }
}
