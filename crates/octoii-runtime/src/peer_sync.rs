use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, RwLock},
};

use ed25519_dalek::{SigningKey, VerifyingKey};
use octoii_tunnel::{AdmissionPolicy, AuthDecision, ICE_ALPN, Keypair, PeerId, Tunnel};
use siphon_store::{DeviceId, DeviceRoster, Permission, PersonalVerifier, ScopeId, StoreError};

use crate::{EXEC_ALPN, Error, Result, hub::PEER_HUB_ALPN};

pub fn keypair(key: &SigningKey) -> Keypair {
    Keypair::from_bytes(key.to_bytes())
}

pub fn peer_id(device: DeviceId) -> Result<PeerId> {
    Ok(PeerId::from_bytes(device.0).map_err(std::io::Error::other)?)
}

/// Applies the catalog roster to the transport's connection-level admission.
#[derive(Clone)]
pub struct RosterAuthorizer {
    scope: ScopeId,
    authority: VerifyingKey,
    state: Arc<RosterState>,
}

struct RosterState {
    refresh: Mutex<()>,
    current: RwLock<CatalogMembership>,
}

struct CatalogMembership {
    stamp: siphon_store::ChunkId,
    revision: u64,
    readers: BTreeSet<PeerId>,
    executors: BTreeSet<PeerId>,
}

impl RosterAuthorizer {
    pub fn new(authority: VerifyingKey, history: Vec<DeviceRoster>) -> Result<Self> {
        let scope = history.last().ok_or(Error::MissingScopeRoster)?.scope_id;
        let current = verify_membership(authority, scope, history)?;
        Ok(Self {
            scope,
            authority,
            state: Arc::new(RosterState {
                refresh: Mutex::new(()),
                current: RwLock::new(current),
            }),
        })
    }

    pub fn refresh(&self, tunnel: &Tunnel, history: Vec<DeviceRoster>) -> Result<()> {
        let latest = history.last().ok_or(Error::MissingScopeRoster)?;
        let stamp = latest.id()?;
        let _refresh = self
            .state
            .refresh
            .lock()
            .map_err(|_| StoreError::Poisoned)?;
        let revoked: BTreeSet<_> = {
            let mut current = self
                .state
                .current
                .write()
                .map_err(|_| StoreError::Poisoned)?;
            if current.stamp == stamp {
                return Ok(());
            }
            if latest.revision <= current.revision {
                return Err(StoreError::RollbackAttack.into());
            }
            let trusted = history
                .iter()
                .find(|roster| roster.revision == current.revision);
            if trusted.map(DeviceRoster::id).transpose()? != Some(current.stamp) {
                return Err(StoreError::RollbackAttack.into());
            }
            let next = verify_membership(self.authority, self.scope, history)?;
            let previous = std::mem::replace(&mut *current, next);
            previous
                .readers
                .difference(&current.readers)
                .chain(previous.executors.difference(&current.executors))
                .copied()
                .collect()
        };
        // Connection admission acquires the router's peer lock before calling authorize.
        for peer in revoked {
            tunnel.disconnect(peer);
        }
        Ok(())
    }
}

impl AdmissionPolicy for RosterAuthorizer {
    fn authorize(&self, peer: PeerId, alpn: &[u8]) -> AuthDecision {
        let allowed = self.state.current.read().is_ok_and(|current| match alpn {
            PEER_HUB_ALPN | ICE_ALPN => current.readers.contains(&peer),
            EXEC_ALPN => current.executors.contains(&peer),
            _ => false,
        });
        if allowed {
            AuthDecision::Allow
        } else {
            AuthDecision::Deny("peer is not authorized by the catalog roster".into())
        }
    }
}

fn verify_membership(
    authority: VerifyingKey,
    scope: ScopeId,
    history: Vec<DeviceRoster>,
) -> Result<CatalogMembership> {
    let mut verifier = PersonalVerifier::new(authority);
    for roster in &history {
        if roster.scope_id != scope {
            return Err(StoreError::Unauthorized.into());
        }
        verifier.install_roster(roster.clone())?;
    }
    let latest = history.last().ok_or(Error::MissingScopeRoster)?;
    let mut readers = BTreeSet::new();
    let mut executors = BTreeSet::new();
    for (&id, entry) in &latest.devices {
        if entry.permissions.contains(&Permission::Read) {
            let peer = peer_id(id)?;
            readers.insert(peer);
            if entry.permissions.contains(&Permission::Write) {
                executors.insert(peer);
            }
        }
    }
    Ok(CatalogMembership {
        stamp: latest.id()?,
        revision: latest.revision,
        readers,
        executors,
    })
}

impl crate::LocalProfile {
    /// Verify ciphertext and pin it until the caller publishes the peer ref.
    pub async fn verify_peer_head(
        &self,
        head: &siphon_store::SignedRefHead,
    ) -> Result<siphon_store::ChunkPin> {
        self.peer_roster_history(head.scope_id)?;
        let scope = self.scope(head.scope_id)?;
        let authority = self.scope_authority(head.scope_id)?;
        crate::hub::verify_local_graph(
            head,
            scope.reader().chunks(),
            &authority.verifier,
            &authority.membership,
        )
        .await
    }

    /// Resolve the ciphertext addresses reachable from trusted refs in one scope.
    pub async fn peer_chunk_ids(
        &self,
        id: ScopeId,
    ) -> Result<std::collections::HashSet<siphon_store::ChunkId>> {
        use siphon_db::{BlobStore, DbError};

        self.peer_roster_history(id)?;
        let scope = self.scope(id)?;
        let reader = scope.reader();
        let store = reader.chunks();
        let epoch = store.begin_gc()?;
        let authority = self.scope_authority(id)?;
        let mut ids = std::collections::HashSet::new();
        for head in epoch.heads().iter().filter(|head| head.scope_id == id) {
            let _retention = crate::hub::verify_local_graph(
                head,
                store,
                &authority.verifier,
                &authority.membership,
            )
            .await?;
            ids.extend(reader.reachable_retained_head_ids(head, usize::MAX).await?);
            let snapshot = reader.snapshot_at(Some(head.clone())).await?;
            for cap in crate::sync::blob_references(&scope, &snapshot).await? {
                for key_epoch in (0..=authority.roster.key_epoch).rev() {
                    let Ok(crypto) = authority.crypto(key_epoch) else {
                        continue;
                    };
                    let verified = async {
                        let blobs = BlobStore::new(store, &crypto);
                        let mut stream = blobs.reader(&cap).await?;
                        while stream.next_chunk().await?.is_some() {}
                        blobs.reachable_ids(&cap).await
                    }
                    .await;
                    match verified {
                        Ok(blob_ids) => {
                            ids.extend(blob_ids);
                            break;
                        }
                        Err(DbError::Store(StoreError::MissingChunk(_))) => {}
                        Err(error) if crate::sync::wrong_epoch(&error) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        Ok(ids)
    }
}
