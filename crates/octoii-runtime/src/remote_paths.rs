use octoii_client::reactive::{PeerPath, PeerRoute, ReactiveStore};
use octoii_tunnel::{Path, PeerId, Via};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

fn peer_path(path: Path) -> PeerPath {
    let via = match path.via {
        Via::Direct => PeerRoute::Direct,
        Via::Ice => PeerRoute::Ice,
        Via::Relay => PeerRoute::Relay,
        Via::Custom(route) => PeerRoute::Custom(route),
    };
    PeerPath {
        via,
        rtt_ms: u64::try_from(path.rtt.as_millis()).unwrap_or(u64::MAX),
    }
}

pub(crate) struct PeerPathBindings {
    store: ReactiveStore,
    watches: Mutex<PathWatches>,
    alive: watch::Sender<()>,
}

#[derive(Default)]
struct PathWatches {
    next: u64,
    peers: BTreeMap<String, BTreeMap<u64, Option<PeerPath>>>,
}

impl PeerPathBindings {
    pub(crate) fn new(store: ReactiveStore) -> Self {
        Self {
            store,
            watches: Mutex::default(),
            alive: watch::channel(()).0,
        }
    }

    pub(crate) fn watch(self: &Arc<Self>, peer: PeerId, mut paths: watch::Receiver<Option<Path>>) {
        let peer = hex::encode(peer.as_bytes());
        let id = {
            let mut watches = self.watches.lock().expect("peer path watch lock");
            let id = watches.next;
            watches.next += 1;
            let current = (*paths.borrow_and_update()).map(peer_path);
            let sessions = watches.peers.entry(peer.clone()).or_default();
            sessions.insert(id, current);
            self.store.set_peer_path(&peer, latest_path(sessions));
            id
        };
        let binding = Arc::downgrade(self);
        let mut alive = self.alive.subscribe();
        tokio::spawn(async move {
            loop {
                let update = tokio::select! {
                    _ = alive.changed() => return,
                    update = paths.changed() => update,
                };
                let Some(binding) = binding.upgrade() else {
                    return;
                };
                let mut watches = binding.watches.lock().expect("peer path watch lock");
                let sessions = watches.peers.get_mut(&peer).expect("registered peer watch");
                if update.is_ok() {
                    sessions.insert(id, (*paths.borrow_and_update()).map(peer_path));
                    binding.store.set_peer_path(&peer, latest_path(sessions));
                } else {
                    sessions.remove(&id);
                    binding.store.set_peer_path(&peer, latest_path(sessions));
                    if sessions.is_empty() {
                        watches.peers.remove(&peer);
                    }
                    return;
                }
            }
        });
    }
}

impl Drop for PeerPathBindings {
    fn drop(&mut self) {
        let watches = self.watches.get_mut().expect("peer path watch lock");
        for peer in watches.peers.keys() {
            self.store.set_peer_path(peer, None);
        }
    }
}

fn latest_path(sessions: &BTreeMap<u64, Option<PeerPath>>) -> Option<PeerPath> {
    sessions.values().rev().find_map(|path| *path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_client::reactive::Source;
    use octoii_core::{
        agent::AgentState,
        schema::{STATE, encode},
    };
    use siphon_db::KeyDiff;
    use std::time::Duration;

    #[tokio::test]
    async fn peer_path_changes_share_threads_and_prefer_the_latest_live_session() {
        let store = ReactiveStore::default();
        store
            .durable(
                &Source::Thread("thread".into()),
                &[KeyDiff::Put {
                    key: STATE.into(),
                    value: encode(&AgentState::default()).unwrap(),
                }],
            )
            .unwrap();
        let bindings = Arc::new(PeerPathBindings::new(store.clone()));
        let peer = octoii_tunnel::Keypair::generate().peer_id();
        let key = hex::encode(peer.as_bytes());
        let path = |via, ms| Path {
            via,
            rtt: Duration::from_millis(ms),
        };
        let (original, paths) = watch::channel(Some(path(Via::Relay, 25)));
        bindings.watch(peer, paths);
        let mut updates = store.subscribe();
        let initial = store.snapshot();
        assert_eq!(
            initial.catalog.peer_paths[&key],
            PeerPath {
                via: PeerRoute::Relay,
                rtt_ms: 25
            }
        );

        original.send_replace(Some(path(Via::Ice, 8)));
        tokio::time::timeout(Duration::from_secs(2), updates.changed())
            .await
            .unwrap()
            .unwrap();
        let updated = store.snapshot();
        assert_eq!(
            updated.catalog.peer_paths[&key],
            PeerPath {
                via: PeerRoute::Ice,
                rtt_ms: 8
            }
        );
        assert!(!Arc::ptr_eq(&initial.catalog, &updated.catalog));
        assert!(Arc::ptr_eq(
            &initial.threads["thread"],
            &updated.threads["thread"]
        ));

        let (replacement, paths) = watch::channel(Some(path(Via::Direct, 3)));
        bindings.watch(peer, paths);
        let current = updates.borrow_and_update().clone();
        original.send_replace(Some(path(Via::Relay, 50)));
        drop(original);
        tokio::task::yield_now().await;
        assert!(Arc::ptr_eq(&current, &store.snapshot()));
        assert_eq!(
            current.catalog.peer_paths[&key],
            PeerPath {
                via: PeerRoute::Direct,
                rtt_ms: 3
            }
        );

        drop(replacement);
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            updates.wait_for(|projection| projection.catalog.peer_paths.is_empty()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(store.snapshot().catalog.peer_paths.is_empty());
    }
}
