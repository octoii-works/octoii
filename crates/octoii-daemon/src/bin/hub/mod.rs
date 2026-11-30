mod checkpoint;
mod transport;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use octoii_runtime::hub::{AUDIENCE_REQUEST, HubReply, HubRequest, new_audience};
use siphon_durable::Clock;
use siphon_hub::{PublicRelayCx, SyncHubHandler};
use siphon_store::{DeviceRoster, PersonalVerifier, ScopeId, StoreError};
use siphon_tokio::{TokioClock, TokioPackStore};

use self::checkpoint::RosterCheckpoint;
use super::Result;

pub(super) use self::transport::{serve_http, serve_tcp};

const MAX_SKEW_MS: u64 = 60_000;
const REPLAY_CAPACITY: usize = 16_384;

struct ScopeHub {
    handler: SyncHubHandler<TokioPackStore, PersonalVerifier>,
    checkpoint: RosterCheckpoint,
}

pub(super) struct NativeHub {
    audience: [u8; 32],
    clock: TokioClock,
    scopes: BTreeMap<ScopeId, ScopeHub>,
}

impl NativeHub {
    pub(super) async fn open(
        root: &Path,
        authority: VerifyingKey,
        rosters: &[PathBuf],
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
            let store =
                TokioPackStore::open(root.join("scopes").join(hex::encode(scope.0))).await?;
            let checkpoint = RosterCheckpoint::new(&checkpoints, scope);
            let verifier = checkpoint
                .open(&store, authority, bootstrap.remove(&scope))
                .await?;
            let context = PublicRelayCx::new(scope, audience, MAX_SKEW_MS, REPLAY_CAPACITY);
            hubs.insert(
                scope,
                ScopeHub {
                    handler: SyncHubHandler::new(context, store, verifier),
                    checkpoint,
                },
            );
        }
        Ok(Self {
            audience,
            clock: TokioClock::new(),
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
            Some(scope) => {
                scope
                    .handler
                    .handle(
                        request,
                        incoming.operation(),
                        self.clock.now_ms(),
                        &scope.checkpoint,
                    )
                    .await
            }
            None => Err(StoreError::Unauthorized.into()),
        };
        HubReply::encode(request.nonce, response)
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

    use octoii_runtime::{LocalProfile, hub::HubClient};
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
        let hub = NativeHub::open(&disk, authority, &rosters).await.unwrap();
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

        let hub = NativeHub::open(&disk, authority, &[]).await.unwrap();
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
}
