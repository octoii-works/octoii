use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, RwLock},
};

use ed25519_dalek::{SigningKey, VerifyingKey};
use octoii_tunnel::{AdmissionPolicy, AuthDecision, ICE_ALPN, Keypair, PeerId, Tunnel};
use siphon_store::{DeviceId, DeviceRoster, Permission, PersonalVerifier, ScopeId, StoreError};

use crate::{EXEC_ALPN, Error, Result};
pub use siphon_node::transport::{SYNC_ALPN, SYNC_BULK_ALPN};

mod live;
mod transfer;
mod wire;
pub use wire::PeerSyncInbox;
pub(crate) use wire::{PeerSyncRoutes, SyncScopes, sync_peer};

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
            SYNC_ALPN | SYNC_BULK_ALPN | ICE_ALPN => current.readers.contains(&peer),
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

#[cfg(test)]
impl crate::LocalProfile {
    /// Resolve the ciphertext reachable from the authenticated scope.
    pub(crate) async fn peer_chunk_ids(
        &self,
        id: ScopeId,
    ) -> Result<std::collections::HashSet<siphon_store::ChunkId>> {
        self.peer_roster_history(id)?;
        let scope = self.scope(id)?;
        let authority = self.scope_authority(id)?;
        let reader = scope.reader();
        let epoch = reader.chunks().begin_gc()?;
        let mut ids = std::collections::HashSet::new();
        for head in epoch.heads().iter().filter(|head| head.scope_id == id) {
            ids.extend(reader.reachable_retained_head_ids(head, usize::MAX).await?);
            let snapshot = reader.snapshot_at(Some(head.clone())).await?;
            transfer::mark_blobs(&authority, &scope, &snapshot, &mut ids).await?;
        }
        Ok(ids)
    }
}
