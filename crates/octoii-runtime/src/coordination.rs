use octoii_client::profile::{CODEC, PADDING, SUITE, ScopeVerifier};
use std::sync::Arc;

use octoii_edge::{EdgeSyncClient, HubCoordinatedRefStore, HubCredential};
use siphon_db::{BlobCap, Scope, ScopeConfig};
use siphon_store::{DynRefStore, EncryptedChunkAccess, Permission, PersonalMembership, ScopeId};
use siphon_tokio::{TokioPackStore, TokioWorkPool};

use crate::{Error, LocalProfile, Result};

pub(crate) type ExecutionScope<R = DynRefStore> =
    Scope<TokioPackStore, R, ScopeVerifier, PersonalMembership, TokioWorkPool>;

impl LocalProfile {
    pub(crate) fn execution_scope(
        &self,
        id: ScopeId,
        hub: Option<&EdgeSyncClient>,
    ) -> Result<ExecutionScope> {
        if hub.is_some_and(EdgeSyncClient::is_tunnel) {
            return Err(Error::HubRequired);
        }
        let authority = self.scope_authority(id)?;
        let mut config = ScopeConfig::new(id);
        config.key_epoch = authority.roster.key_epoch;
        config.auth_ref = Some(authority.roster.id()?);
        let signing_key = self.sync_signer();
        let mirror = self.scope(id)?;
        let chunks = mirror.reader().chunks().clone();
        let refs = match hub {
            Some(client) => {
                let credential =
                    HubCredential::new(signing_key.clone(), config.auth_ref, config.key_epoch);
                let verification = self.scope_authority(id)?;
                DynRefStore::new(HubCoordinatedRefStore::new(
                    mirror,
                    client.clone(),
                    credential,
                    (verification.verifier, verification.membership),
                ))
            }
            None => {
                self.require_local_execution_authority(id)?;
                DynRefStore::new(chunks.clone())
            }
        };
        let access = EncryptedChunkAccess::new(chunks, authority.membership, SUITE, CODEC, PADDING);
        Ok(Scope::new(
            siphon_db::ScopeReader::new(
                access,
                refs,
                authority.verifier,
                config,
                Arc::clone(self.cache()),
            ),
            signing_key,
            TokioWorkPool::default(),
        ))
    }

    pub(crate) async fn upload_effect_blobs(
        &self,
        scope: &ExecutionScope,
        hub: &EdgeSyncClient,
        blobs: Vec<BlobCap>,
    ) -> Result<()> {
        if blobs.is_empty() {
            return Ok(());
        }
        let roster = self.roster(scope.id())?;
        let credential =
            HubCredential::new(self.sync_signer(), Some(roster.id()?), roster.key_epoch);
        let snapshot = scope.reader().snapshot().await?;
        let access = hub
            .blob_access(scope.id(), &credential, scope.reader().chunks())
            .await?;
        for blob in blobs {
            access.upload_blob(&blob, snapshot.crypto()).await?;
        }
        Ok(())
    }

    pub fn require_local_execution_authority(&self, scope: ScopeId) -> Result<()> {
        let roster = self.roster(scope)?;
        if roster
            .devices
            .values()
            .filter(|device| device.permissions.contains(&Permission::AcquireLease))
            .nth(1)
            .is_some()
        {
            return Err(Error::HubRequired);
        }
        Ok(())
    }
}
