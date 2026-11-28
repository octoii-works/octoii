use octoii_edge::{PeerSyncInbox, SyncHubHandler};

use crate::{LocalProfile, Result, membership::PublicRosterVerifier};

impl LocalProfile {
    /// Serve the opaque hub protocol against this profile's ciphertext store.
    pub async fn serve_peer_sync(&self, inbox: PeerSyncInbox) -> Result<()> {
        let verifier = PublicRosterVerifier::new(self.directory(), self.authority_id())?;
        let hub = SyncHubHandler::new(self.catalog().reader().chunks().clone(), verifier);
        inbox.serve(&hub).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use octoii_core::{
        agent::{InboxItem, MessagePart, UserMessage},
        catalog::{DeviceProfile, device_key},
        llm::InputContent,
        permissions::Mode,
        schema::INBOX,
    };
    use octoii_edge::{PeerSyncHandler, SYNC_ALPN};
    use octoii_tunnel::Router;
    use siphon_db::KeyRange;
    use siphon_store::{DeviceId, ScopeId};

    use super::*;
    use octoii_client::{NewThread, PeerTunnelConfig};

    fn message(device: DeviceId, text: &str) -> InboxItem {
        InboxItem::SubmitMessage(UserMessage {
            sender_device: device,
            parts: vec![MessagePart::Content(InputContent::text(text))],
            active_view: None,
        })
    }

    async fn assert_scope_converged(owner: &LocalProfile, peer: &LocalProfile, id: ScopeId) {
        let left = owner.scope(id).unwrap();
        let right = peer.scope(id).unwrap();
        let left = left.reader();
        let right = right.reader();
        let left_snapshot = left.snapshot().await.unwrap();
        let right_snapshot = right.snapshot().await.unwrap();
        assert_eq!(left_snapshot.ref_hash(), right_snapshot.ref_hash());
        assert_eq!(
            left.range(&left_snapshot, KeyRange::default())
                .await
                .unwrap(),
            right
                .range(&right_snapshot, KeyRange::default())
                .await
                .unwrap(),
        );
    }

    #[tokio::test]
    async fn roster_authorized_profiles_converge_catalog_and_thread_bytes_over_a_direct_tunnel() {
        let owner_dir = tempfile::tempdir().unwrap();
        let peer_dir = tempfile::tempdir().unwrap();
        let owner = LocalProfile::init(owner_dir.path()).await.unwrap();
        let thread = owner
            .create_thread(NewThread {
                title: "Direct peer sync".into(),
                model: "fixture/unused".into(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let request = LocalProfile::device_request(peer_dir.path(), "Peer".into()).unwrap();
        let grant = owner.add_device(&request).await.unwrap();
        let peer = LocalProfile::join(peer_dir.path(), grant, owner.authority_id())
            .await
            .unwrap();

        let (sync, inbox) = PeerSyncHandler::new();
        let router = Router::builder()
            .authorizer(owner.tunnel_authorizer().unwrap())
            .route(SYNC_ALPN, sync)
            .build();
        let tunnel = owner.bind_tunnel(&router, &[], &[]).await.unwrap();
        let address = tunnel.addr();
        assert_eq!(*address.peer.as_bytes(), owner.device_id().0);
        assert!(!address.direct.is_empty());
        owner.advertise_tunnel(&tunnel).await.unwrap();
        owner
            .enqueue(
                &thread.id,
                &message(owner.device_id(), "initial thread bytes"),
            )
            .await
            .unwrap();

        let exercise = async {
            assert!(peer.threads().await.unwrap().is_empty());
            peer.sync_peer(
                owner.device_id(),
                PeerTunnelConfig {
                    relays: vec![],
                    direct_addrs: address.direct,
                },
            )
            .await
            .unwrap();
            assert_eq!(peer.thread(&thread.id).await.unwrap().title, thread.title);
            let advertised = peer
                .catalog_value::<DeviceProfile>(device_key(owner.device_id()))
                .await
                .unwrap()
                .unwrap();
            assert!(!advertised.direct_addrs.is_empty());
            assert_scope_converged(&owner, &peer, owner.catalog().id()).await;
            assert_scope_converged(&owner, &peer, thread.scope_id).await;

            owner
                .set_secret("owner-only", "owner".into())
                .await
                .unwrap();
            peer.set_secret("peer-only", "peer".into()).await.unwrap();
            owner
                .enqueue(&thread.id, &message(owner.device_id(), "from owner"))
                .await
                .unwrap();
            peer.enqueue(&thread.id, &message(peer.device_id(), "from peer"))
                .await
                .unwrap();
            peer.sync_peer(owner.device_id(), PeerTunnelConfig::default())
                .await
                .unwrap();
            assert_eq!(
                owner.secret_names().await.unwrap(),
                ["owner-only", "peer-only"]
            );
            let scope = peer.scope(thread.scope_id).unwrap();
            let reader = scope.reader();
            let snapshot = reader.snapshot().await.unwrap();
            assert_eq!(
                reader
                    .range(&snapshot, KeyRange::prefix(INBOX))
                    .await
                    .unwrap()
                    .len(),
                3
            );
            assert_scope_converged(&owner, &peer, owner.catalog().id()).await;
            assert_scope_converged(&owner, &peer, thread.scope_id).await;
        };
        tokio::select! {
            outcome = tokio::time::timeout(Duration::from_secs(20), exercise) => outcome.unwrap(),
            result = owner.serve_peer_sync(inbox) => panic!("peer sync service stopped: {result:?}"),
        }
        tunnel.close().await;
    }
}
