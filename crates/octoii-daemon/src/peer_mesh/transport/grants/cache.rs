use std::{
    collections::{HashMap, VecDeque},
    fs::Metadata,
    os::unix::fs::MetadataExt,
    sync::Arc,
};

use octoii_core::HostId;

use super::VerifiedExecPeer;

const MAX_CACHED_PEERS: usize = 128;

/// The current file's stamp includes changes to contents and atomic replacements.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Stamp {
    inode: (u64, u64),
    changed: (i64, i64),
    modified: (i64, i64),
    length: u64,
}

impl Stamp {
    pub(super) fn new(metadata: &Metadata) -> Self {
        Self {
            inode: (metadata.dev(), metadata.ino()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            length: metadata.len(),
        }
    }
}

struct Cached {
    stamp: Stamp,
    grant: Arc<VerifiedExecPeer>,
}

#[derive(Default)]
pub(super) struct GrantCache {
    entries: HashMap<HostId, Cached>,
    recency: VecDeque<HostId>,
}

impl GrantCache {
    pub(super) fn get(&mut self, peer: HostId, stamp: Stamp) -> Option<Arc<VerifiedExecPeer>> {
        let entry = self.entries.get(&peer)?;
        if entry.stamp != stamp {
            self.remove(peer);
            return None;
        }
        let grant = entry.grant.clone();
        self.recency.retain(|host| *host != peer);
        self.recency.push_back(peer);
        Some(grant)
    }

    pub(super) fn insert(&mut self, peer: HostId, stamp: Stamp, grant: Arc<VerifiedExecPeer>) {
        self.remove(peer);
        if self.entries.len() >= MAX_CACHED_PEERS
            && let Some(oldest) = self.recency.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(peer, Cached { stamp, grant });
        self.recency.push_back(peer);
    }

    pub(super) fn remove(&mut self, peer: HostId) {
        if self.entries.remove(&peer).is_some() {
            self.recency.retain(|host| *host != peer);
        }
    }
}

#[cfg(test)]
mod tests {
    use octoii_e2ee::{DeviceRoster, ScopeId, ScopeKeyMode};
    use std::collections::BTreeMap;

    use super::*;
    use crate::peer_mesh::transport::grants::GrantRecord;

    #[test]
    fn bounded_cache_retains_the_new_entry_at_capacity() {
        let stamp = Stamp::new(&tempfile::tempfile().unwrap().metadata().unwrap());
        let mut cache = GrantCache::default();
        for id in 0..=MAX_CACHED_PEERS {
            let mut bytes = [0; 32];
            bytes[..8].copy_from_slice(&(id as u64).to_le_bytes());
            let peer = HostId(bytes);
            cache.insert(
                peer,
                stamp,
                Arc::new(VerifiedExecPeer {
                    record: GrantRecord {
                        receiver: HostId([0; 32]),
                        peer,
                        revision: [0; 16],
                        workspaces: BTreeMap::new(),
                        roster: Vec::new(),
                    },
                    roster: DeviceRoster::new(ScopeId([0; 16]), 0, 0, ScopeKeyMode::Enveloped),
                }),
            );
            assert!(cache.get(peer, stamp).is_some());
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_PEERS);
    }
}
