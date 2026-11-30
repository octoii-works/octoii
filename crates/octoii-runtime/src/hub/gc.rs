use std::{
    collections::{BTreeSet, HashSet},
    time::Duration,
};

use siphon_hub::{HubResponse, ReachabilityDigest, ReachabilityView};
use siphon_store::{Permission, ScopeId, StoreError};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::{LocalProfile, Result, storage_gc::mark_scope_head};

use super::{HubBlobAccess, HubClient, HubCredential};

const INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HubGcProposal {
    Accepted,
    Deferred,
}

impl LocalProfile {
    /// Attest all roots in the Hub's committed view using this scope's admin credential.
    pub async fn propose_hub_gc(&self, client: &HubClient, id: ScopeId) -> Result<HubGcProposal> {
        let authority = self.scope_authority(id)?;
        let roster = &authority.roster;
        let Some(device) = roster.devices.get(&self.device_id()) else {
            return Ok(HubGcProposal::Deferred);
        };
        if !device.permissions.contains(&Permission::Admin) {
            return Ok(HubGcProposal::Deferred);
        }
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        let hub = client.hub(id, &credential).await?;
        let Some(canonical) = hub.head().await? else {
            return Ok(HubGcProposal::Deferred);
        };

        // A revoked device may still own a retained detached head.
        let history = self.peer_roster_history(id)?;
        let writers: BTreeSet<_> = history
            .iter()
            .flat_map(|roster| roster.devices.keys())
            .collect();
        let mut heads = vec![canonical];
        for &writer in writers {
            if let Some(branch) = hub.branch(writer).await? {
                heads.push(branch);
            }
        }
        let view = ReachabilityView::from_heads(id, &heads)?;
        let scope = self.scope(id)?;
        let store = scope.reader().chunks();
        let blobs = HubBlobAccess::new(store, &hub);
        let mut live = HashSet::new();
        for head in heads {
            let (head, _pin) = match hub
                .receive(
                    id,
                    store,
                    (&authority.verifier, &authority.membership),
                    head,
                )
                .await
            {
                Ok(verified) => verified,
                Err(error) => {
                    tracing::debug!(%error, "could not verify Hub reachability head");
                    return Ok(HubGcProposal::Deferred);
                }
            };
            if let Err(error) =
                mark_scope_head(self, &head, usize::MAX, blobs.chunks(), &mut live).await
            {
                tracing::debug!(%error, "Hub reachability graph is incomplete");
                return Ok(HubGcProposal::Deferred);
            }
        }

        let digest = ReachabilityDigest::build_16(view, live)?;
        match hub.propose_reachability(&digest).await {
            Ok(HubResponse::Stored) => Ok(HubGcProposal::Accepted),
            Err(siphon_hub::HubError::Store(StoreError::ReadOnly | StoreError::EpochFenced(_))) => {
                Ok(HubGcProposal::Deferred)
            }
            Err(error) => Err(error.into()),
            Ok(_) => Err(StoreError::InvalidFormat("expected Hub reachability receipt").into()),
        }
    }
}

pub(crate) async fn run_maintenance(profile: &LocalProfile, client: &HubClient) {
    // Stagger the first Hub walk from local storage maintenance.
    let mut timer = interval_at(Instant::now() + INTERVAL / 2, INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let rosters = match profile.current_rosters() {
            Ok(rosters) => rosters,
            Err(error) => {
                tracing::warn!(%error, "could not load rosters for Hub collection");
                continue;
            }
        };
        for roster in rosters {
            if let Err(error) = Box::pin(profile.propose_hub_gc(client, roster.scope_id)).await {
                tracing::warn!(%error, "could not propose Hub collection");
            }
        }
    }
}
